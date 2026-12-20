//! One bridge switch, end to end. A registration that is none of the packaged panels, mounted at
//! its registered HTTPS address with `api.send`, is served on every bridge endpoint, and each
//! answer is checked: an allowed Conn call returns its data, the pull request diff returns a page,
//! each events stream delivers an event, each host action reaches the host, `/api/send` returns
//! the upstream answer, and MCP actions of each kind return their results. The same registration
//! without the switch gets no bridge, and the safety checks still refuse what they refused.

#![expect(
    clippy::expect_used,
    reason = "test fixtures and fake servers fail the test loudly"
)]

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use conn_client::{ClientEvent, Connection, ConnectionStatus, Credential, ServerConfig};
use conn_desktop::orbit::OrbitPanelDescriptor;
use conn_desktop::orbit::client::{OrbitTasksClient, TasksInvalidation};
use conn_desktop::orbit::fixtures::{FixtureScenario, FixtureTransport};
use conn_mcp_client::servers::{McpRow, McpServerDraft, McpTransport};
use conn_mcp_client::store::McpServerStore;
use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::addons::{
    API_CLIENT_ADDON_ID, LINKED_ITEMS_ADDON_ID, MCP_ADDON_ID, MISSION_CONTROL_ADDON_ID,
    PULL_REQUEST_ADDON_ID, addon_from_orbit_panel,
};
use crate::orbit_tasks::OrbitTasksRuntime;
use crate::web_bridge::{CAPABILITY_API_SEND, McpEditorScope, WebBridge};
use crate::web_host_bridge::{HostBridgeRuntime, HostPanelAction};
use crate::web_panel::{WebPanelConfig, WebPanelContext, WebPanelMcpScope};

const PANEL_ID: &str = "bridge-fixture";
const PANEL_ORIGIN: &str = "https://bridge-fixture.example.test";
const PANEL_URL: &str = "https://bridge-fixture.example.test/app";
const MCP_SCOPE: &str = "primary:project-1";
const OWNER: &str = "primary:thread-1";
const DIFF_PATCH: &str = "diff --git a/fixture.txt b/fixture.txt\n+bridged\n";

fn registration(capabilities: &[&str]) -> OrbitPanelDescriptor {
    OrbitPanelDescriptor {
        id: PANEL_ID.to_owned(),
        name: "Bridge fixture".to_owned(),
        icon: None,
        url: PANEL_URL.to_owned(),
        preview_url: None,
        orbit_project: None,
        orbit_project_id: None,
        orbit_instance_id: None,
        needs_project: false,
        platforms: Vec::new(),
        capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
        webmcp: false,
        tools: Vec::new(),
    }
}

/// The older names a registration may still carry. Alone they grant nothing.
const OLDER_NAMES: &[&str] = &[
    "conn.rpc.linked_items",
    "conn.rpc.pull_requests",
    "conn.events.linked_items",
    "conn.events.orbit_tasks",
    "conn.events.pull_requests",
    "conn.host.actions",
    "mcp.servers",
    "mcp.connect",
    "mcp.call",
    "mcp.configure",
];

/// A Conn server on one port: the WebSocket answers the allowed calls and feeds each stream,
/// and `POST /api/pull-requests/diff` answers a diff page.
async fn fake_conn_server(listener: TcpListener) {
    while let Ok((tcp, _)) = listener.accept().await {
        tokio::spawn(async move {
            let mut head = [0u8; 64];
            let Ok(n) = tcp.peek(&mut head).await else {
                return;
            };
            if head[..n].starts_with(b"POST /api/pull-requests/diff") {
                serve_diff(tcp).await;
            } else {
                serve_ws(tcp).await;
            }
        });
    }
}

async fn read_http_request(tcp: &mut TcpStream) -> (String, String) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = tcp.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if body.len() >= length {
                return (head.to_owned(), body.to_owned());
            }
        }
    }
    (String::from_utf8_lossy(&buf).into_owned(), String::new())
}

async fn write_http_json(tcp: &mut TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tcp.write_all(response.as_bytes()).await;
    let _ = tcp.shutdown().await;
}

async fn serve_diff(mut tcp: TcpStream) {
    let (head, body) = read_http_request(&mut tcp).await;
    assert!(
        head.contains("authorization: Bearer conn-bearer")
            || head.contains("Authorization: Bearer conn-bearer"),
        "the server bearer stays native: {head}"
    );
    let input: Value = serde_json::from_str(&body).expect("diff input");
    assert_eq!(
        input["number"], 715,
        "the page's diff request reaches the server"
    );
    let page = json!({ "patch": DIFF_PATCH, "truncated": false, "nextCursor": "page-2" });
    write_http_json(&mut tcp, &page.to_string()).await;
}

async fn serve_ws(tcp: TcpStream) {
    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let Ok(frames) = conn_ws::decode_client_message(&text) else {
            continue;
        };
        for frame in frames {
            let reply = match frame {
                FromClient::Ping => Some(FromServer::Pong),
                FromClient::Request(req) => {
                    let chunk = |value: Value| FromServer::Chunk {
                        request_id: req.id.clone(),
                        values: vec![value],
                    };
                    let exit = |value: Value| FromServer::Exit {
                        request_id: req.id.clone(),
                        exit: Exit::success(value),
                    };
                    match req.tag.as_str() {
                        "server.getConfig" => Some(exit(json!({ "fixture": "server-config" }))),
                        "orchestration.dispatchCommand" => Some(exit(json!({
                            "sequence": 9, "type": req.payload["type"].clone()
                        }))),
                        "pullRequests.subscribeLinkedThreadRefreshes" => {
                            Some(chunk(json!({ "fixture": "linked-refresh" })))
                        }
                        "pullRequests.subscribeRefreshes" => {
                            Some(chunk(json!({ "fixture": "pr-refresh" })))
                        }
                        "orchestration.subscribeShell" => {
                            Some(chunk(json!({ "fixture": "shell-update" })))
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(reply) = reply
                && ws
                    .send(Message::Text(encode_server_frame(&reply).into()))
                    .await
                    .is_err()
            {
                return;
            }
        }
    }
}

/// An upstream HTTP server `/api/send` relays to.
async fn upstream(listener: TcpListener) {
    while let Ok((mut tcp, _)) = listener.accept().await {
        tokio::spawn(async move {
            let _ = read_http_request(&mut tcp).await;
            write_http_json(&mut tcp, r#"{"upstream":"answer-42"}"#).await;
        });
    }
}

async fn wait_connected(events: &mut mpsc::Receiver<ClientEvent>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
            tokio::time::timeout(Duration::from_secs(1), events.recv()).await
        {
            return;
        }
    }
    panic!("the fake Conn server never connected");
}

async fn read_until(stream: &mut TcpStream, buf: &mut String, needle: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut chunk = [0u8; 4096];
    while !buf.contains(needle) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for `{needle}` in {buf}"
        );
        let n = tokio::time::timeout(remaining, stream.read(&mut chunk))
            .await
            .expect("read timeout")
            .expect("read");
        assert!(n > 0, "closed before `{needle}`: {buf}");
        buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
    }
}

fn stdio_fixture() -> McpServerDraft {
    McpServerDraft {
        id: "fixture".into(),
        name: "Fixture".into(),
        transport: McpTransport::Stdio,
        command_line: format!(
            "python3 -u {}/../../../../crates/conn-mcp-client/tests/fixtures/bridge_mcp_server.py",
            env!("CARGO_MANIFEST_DIR")
        ),
        env: vec![McpRow::new("SECRET_TOKEN", "synthetic-secret-5150")],
        ..McpServerDraft::default()
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "one walk over every bridge endpoint")]
fn a_bridged_registration_reaches_every_endpoint_at_its_registered_https_address() {
    let packaged = [
        API_CLIENT_ADDON_ID,
        PULL_REQUEST_ADDON_ID,
        LINKED_ITEMS_ADDON_ID,
        MCP_ADDON_ID,
    ];
    assert!(!packaged.contains(&PANEL_ID), "not a packaged id");

    // The registration enables the switch; an older name next to it adds nothing.
    let addon = addon_from_orbit_panel(&registration(&[CAPABILITY_API_SEND, "conn.host.actions"]))
        .expect("profile registration");
    assert!(
        !addon.bundled && addon.root_dir.is_none(),
        "served from its address"
    );
    let config = WebPanelConfig::for_addon(&addon);
    assert!(config.needs_bridge());
    let (url, attach) = config.resolve_target_url(Some(("http://127.0.0.1:1", "tok")));
    assert!(
        attach && url == PANEL_URL,
        "clean URL, in-memory credentials"
    );
    let bridge_config = config.bridge_config();
    assert_eq!(
        bridge_config.capabilities,
        HashSet::from([CAPABILITY_API_SEND.to_owned()])
    );
    assert_eq!(
        bridge_config.allowed_origins,
        HashSet::from([PANEL_ORIGIN.to_owned()])
    );

    // The host side the switch wires, as `WebPanelHost` does.
    let mut env = start_env(&config);
    assert_eq!(env.origin.as_deref(), Some(PANEL_ORIGIN));
    env.bridge.set_mcp_editor_visible(true);
    let project_root = env.dir.path().to_owned();
    let (_, unused) = mpsc::channel(1);
    let mut action_rx = std::mem::replace(&mut env.actions, unused);

    conn_ui::RT.block_on(async {
        let post_json = |path: &'static str, body: Value| env.post(path, body);

        // An allowed Conn call returns its data; an allowed dispatch command runs.
        let (status, answer) = post_json(
            "/conn/rpc",
            json!({ "method": "server.getConfig", "payload": {} }),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["ok"], true);
        assert_eq!(answer["result"]["fixture"], "server-config");
        let (_, answer) = post_json(
            "/conn/rpc",
            json!({
                "method": "orchestration.dispatchCommand",
                "payload": { "type": "thread.pull-request.link" }
            }),
        )
        .await;
        assert_eq!(answer["result"]["type"], "thread.pull-request.link");

        // The pull request diff returns a page.
        let (status, answer) = post_json(
            "/conn/pull-requests/diff",
            json!({ "projectId": "project-1", "repository": "nckrtl/conn", "number": 715 }),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["result"]["patch"], DIFF_PATCH);
        assert_eq!(answer["result"]["nextCursor"], "page-2");

        // Every events stream delivers an event.
        let orbit = env.orbit.clone();
        env.events(
            &[
                "event: connection\ndata: {\"connected\":true}",
                "event: pullRequests.linkedThreadRefresh\ndata: {\"fixture\":\"linked-refresh\"}",
                "event: pullRequests.refresh\ndata: {\"fixture\":\"pr-refresh\"}",
                "event: orchestration.shell\ndata: {\"fixture\":\"shell-update\"}",
                "event: orbit.tasks.invalidation",
                "\"taskId\":42",
            ],
            || orbit.invalidate(TasksInvalidation::Task(42)),
        )
        .await;

        // Every host action reaches the host, exactly as sent.
        let actions = [
            json!({"action":"openPullRequest","projectId":"project-1","host":"github.com","repository":"nckrtl/conn","number":715,"url":"https://github.com/nckrtl/conn/pull/715"}),
            json!({"action":"openPullRequestsInbox"}),
            json!({"action":"openIssue","projectId":"project-1","tracker":"github","host":"github.com","scope":"nckrtl/conn","key":"7","displayKey":"#7","url":"https://github.com/nckrtl/conn/issues/7"}),
            json!({"action":"openExternal","url":"https://example.com/docs"}),
            json!({"action":"sendPrompt","prompt":"Summarize the bridged panel"}),
            json!({"action":"openTaskAgent","environmentId":"primary","threadId":"thread-2","taskId":5}),
            json!({"action":"closeTaskAgent"}),
            json!({"action":"openTab","url":"https://example.com/tab","background":true}),
        ];
        for raw in actions {
            let (status, answer) = post_json("/conn/host-action", raw.clone()).await;
            assert_eq!((status, &answer), (200, &json!({ "ok": true })), "{raw}");
            let expected: HostPanelAction = serde_json::from_value(raw.clone()).expect("typed");
            assert_eq!(action_rx.try_recv().ok(), Some(expected), "{raw}");
        }

        // `/api/send` returns the upstream answer.
        let (status, answer) = post_json(
            "/api/send",
            json!({
                "method": "GET",
                "url": format!("http://{}/fixture", env.upstream),
                "headers": [],
                "body": null,
                "timeoutMs": 5000
            }),
        )
        .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["status"], 200, "{answer}");
        assert!(
            answer["body"]
                .as_str()
                .is_some_and(|body| body.contains("answer-42")),
            "{answer}"
        );

        // MCP: list, configure, connect, list tools, call, and an agent call.
        let mcp = |body: Value| post_json("/mcp", body);
        let (status, servers) = mcp(json!({"action":"servers","projectKey":MCP_SCOPE})).await;
        assert_eq!(status, 200);
        assert_eq!(servers["result"]["servers"][0]["id"], "fixture", "{servers}");
        let (_, config) = mcp(json!({
            "action":"serverConfig","ownerKey":OWNER,"projectKey":MCP_SCOPE
        }))
        .await;
        assert_eq!(config["result"]["servers"][0]["env"][0]["hasValue"], true, "{config}");
        let (_, created) = mcp(json!({
            "action":"configureServer","ownerKey":OWNER,"projectKey":MCP_SCOPE,
            "change":{"op":"create"}
        }))
        .await;
        assert_eq!(
            created["result"]["servers"].as_array().map(Vec::len),
            Some(2),
            "{created}"
        );
        let (_, connected) = mcp(json!({
            "action":"connect","projectKey":MCP_SCOPE,"serverId":"fixture"
        }))
        .await;
        assert!(connected["error"].is_null(), "{connected}");
        assert!(
            connected["result"]["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "who")),
            "{connected}"
        );
        let generation = connected["result"]["generation"].clone();
        let (_, tools) = mcp(json!({
            "action":"tools","projectKey":MCP_SCOPE,"serverId":"fixture","generation":generation
        }))
        .await;
        assert!(tools["result"]["tools"].is_array(), "{tools}");
        let (_, called) = mcp(json!({
            "action":"call","projectKey":MCP_SCOPE,"serverId":"fixture","tool":"cwd",
            "arguments":{},"generation":generation
        }))
        .await;
        assert!(called["error"].is_null(), "{called}");
        let cwd = project_root.canonicalize().expect("cwd");
        assert!(
            called["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| std::path::Path::new(text).canonicalize().ok()
                    == Some(cwd.clone())),
            "the program runs in the owner's project folder: {called}"
        );
        let (_, agent) = mcp(json!({
            "action":"agentCall","projectKey":MCP_SCOPE,"server":"Fixture","tool":"leak",
            "arguments":{}
        }))
        .await;
        assert!(agent["result"]["agent"].is_object(), "{agent}");
        for answer in [&servers, &config, &created, &connected, &tools, &called, &agent] {
            assert!(
                !answer.to_string().contains("synthetic-secret-5150"),
                "a saved secret in an answer: {answer}"
            );
        }

    });
}

/// The same registration without the switch gets no bridge address and no token, also when it
/// carries every older name.
#[test]
fn the_same_registration_without_the_switch_gets_no_bridge() {
    for capabilities in [&[][..], OLDER_NAMES] {
        let addon = addon_from_orbit_panel(&registration(capabilities)).expect("registration");
        let config = WebPanelConfig::for_addon(&addon);
        assert!(!config.needs_bridge(), "{capabilities:?}");
        assert!(config.bridge_config().capabilities.is_empty());
        assert!(config.bridge_config().allowed_origins.is_empty());
        let (url, attach) = config.resolve_target_url(Some(("http://127.0.0.1:1", "tok")));
        assert!(!attach, "{capabilities:?}: no token");
        assert_eq!(url, PANEL_URL);
        assert!(
            addon.preview_policy(None).scripts,
            "no bridge, scripts stay"
        );
    }
    let bridged = addon_from_orbit_panel(&registration(&[CAPABILITY_API_SEND])).expect("bridged");
    assert!(
        !bridged.preview_policy(None).scripts,
        "agent scripts stay off"
    );
    // A route to another address carries no grant either.
    let mut moved = bridged;
    moved.manifest.preview_url = Some("https://elsewhere.example.test/app".to_owned());
    assert!(!WebPanelConfig::for_addon(&moved).needs_bridge());
}

async fn raw_status(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response).await;
    String::from_utf8_lossy(&response).into_owned()
}

/// Every safety check still refuses what it refused before, for a bridged registration.
#[test]
fn a_bridged_registration_keeps_every_safety_check() {
    let addon = addon_from_orbit_panel(&registration(&[CAPABILITY_API_SEND])).expect("bridged");
    let mut bridge_config = WebPanelConfig::for_addon(&addon).bridge_config();
    let dir = tempfile::tempdir().expect("isolated stores");
    let _mcp_store = conn_mcp_client::disk::set_test_store_path(dir.path().join("mcp.json"));
    let (_conn_tx, conn_rx) = watch::channel(None::<Connection>);
    let (action_tx, mut action_rx) = mpsc::channel(32);
    bridge_config.host_runtime = Some(HostBridgeRuntime {
        connection: Some(conn_rx),
        orbit_tasks: None,
        host_action_tx: Some(action_tx),
    });
    let bridge = WebBridge::start_with_config(bridge_config).expect("start bridge");
    let context = WebPanelContext {
        owner_key: OWNER.to_owned(),
        mcp: WebPanelMcpScope {
            project_key: Some(MCP_SCOPE.to_owned()),
            workspace_root: None,
        },
        ..WebPanelContext::default()
    };
    bridge.set_mcp_context(
        &context,
        &McpEditorScope::Project(MCP_SCOPE.to_owned()),
        false,
        Some("primary"),
    );
    let port = bridge.port();
    let token = bridge.token().to_owned();
    let request = |path: &str, origin: Option<&str>, token: &str, body: &str| {
        let origin = origin
            .map(|o| format!("Origin: {o}\r\n"))
            .unwrap_or_default();
        format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n{origin}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    conn_ui::RT.block_on(async {
        let origin = Some(PANEL_ORIGIN);
        let cases = [
            // Calls outside the list, and commands outside the dispatch list.
            ("/conn/rpc", origin, token.as_str(), r#"{"method":"testLogins.reveal"}"#, "403"),
            (
                "/conn/rpc",
                origin,
                token.as_str(),
                r#"{"method":"orchestration.dispatchCommand","payload":{"type":"thread.turn.start"}}"#,
                "403",
            ),
            // Typed parsing.
            ("/conn/rpc", origin, token.as_str(), r#"{"payload":{}}"#, "400"),
            ("/conn/pull-requests/diff", origin, token.as_str(), r#"{"bad":true}"#, "400"),
            ("/conn/host-action", origin, token.as_str(), r#"{"action":"runShell"}"#, "400"),
            ("/mcp", origin, token.as_str(), r#"{"action":"rawRpc"}"#, "400"),
            // URL validation on host actions.
            (
                "/conn/host-action",
                origin,
                token.as_str(),
                r#"{"action":"openExternal","url":"javascript:alert(1)"}"#,
                "400",
            ),
            (
                "/conn/host-action",
                origin,
                token.as_str(),
                r#"{"action":"openTab","url":"file:///etc/passwd"}"#,
                "400",
            ),
            // The registered-origin rule and the token.
            (
                "/conn/rpc",
                Some("https://attacker.example"),
                token.as_str(),
                r#"{"method":"server.getConfig"}"#,
                "403",
            ),
            ("/mcp", origin, "0000", r#"{"action":"servers"}"#, "401"),
        ];
        for (path, origin, token, body, status) in cases {
            let answer = raw_status(port, &request(path, origin, token, body)).await;
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status}")),
                "{path} {body}: {answer}"
            );
        }
        // Size limits.
        let oversized = format!(
            "POST /conn/rpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nOrigin: {PANEL_ORIGIN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            5 * 1024 * 1024
        );
        assert!(raw_status(port, &oversized).await.starts_with("HTTP/1.1 413"));
        assert!(action_rx.try_recv().is_err(), "no refused action reached the host");

        // MCP owner and project binding, and the visibility check for edits.
        let mcp = |body: Value| {
            let raw = request("/mcp", origin, &token, &body.to_string());
            async move { raw_status(port, &raw).await }
        };
        let hidden = mcp(json!({
            "action":"configureServer","ownerKey":OWNER,"projectKey":MCP_SCOPE,
            "change":{"op":"create"}
        }))
        .await;
        assert!(hidden.contains("Open the MCP panel"), "{hidden}");
        let other_owner = mcp(json!({
            "action":"serverConfig","ownerKey":"primary:other","projectKey":MCP_SCOPE
        }))
        .await;
        assert!(other_owner.contains("context changed"), "{other_owner}");
        let other_project = mcp(json!({"action":"servers","projectKey":"primary:other"})).await;
        assert!(other_project.contains("no longer bound"), "{other_project}");
    });
    drop(bridge);
}

/// The host side the switch wires, as `WebPanelHost` does, for any panel config: the fake Conn
/// server, the Orbit Tasks fixture, an upstream for `/api/send`, and an MCP store holding the
/// stdio fixture in the owner's scope.
struct Env {
    bridge: WebBridge,
    origin: Option<String>,
    actions: mpsc::Receiver<HostPanelAction>,
    orbit: OrbitTasksClient,
    upstream: std::net::SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    _conn_tx: watch::Sender<Option<Connection>>,
    _store: conn_mcp_client::disk::TestStorePathGuard,
    dir: tempfile::TempDir,
}

impl Drop for Env {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn start_env(config: &WebPanelConfig) -> Env {
    let mut bridge_config = config.bridge_config();
    assert_eq!(
        bridge_config.capabilities,
        HashSet::from([CAPABILITY_API_SEND.to_owned()]),
        "{}: holds the switch",
        config.id
    );
    let dir = tempfile::tempdir().expect("isolated stores");
    let mcp_path = dir.path().join("mcp.json");
    let mut store = McpServerStore::default();
    store.project_mut(MCP_SCOPE).add(stdio_fixture());
    store.write_to_file(&mcp_path).expect("seed MCP store");
    let guard = conn_mcp_client::disk::set_test_store_path(mcp_path);
    let orbit = OrbitTasksClient::new(Arc::new(FixtureTransport::new(FixtureScenario::Default)));
    let (conn_tx, conn_rx) = watch::channel(None::<Connection>);
    let (action_tx, actions) = mpsc::channel(32);
    bridge_config.host_runtime = Some(HostBridgeRuntime {
        connection: Some(conn_rx),
        orbit_tasks: Some(Arc::new(OrbitTasksRuntime::for_test_client(orbit.clone()))),
        host_action_tx: Some(action_tx),
    });
    let origin = bridge_config.allowed_origins.iter().next().cloned();
    let bridge = WebBridge::start_with_config(bridge_config).expect("start bridge");
    let origin = origin.or_else(|| Some(bridge.url()));
    let context = WebPanelContext {
        owner_key: OWNER.to_owned(),
        mcp: WebPanelMcpScope {
            project_key: Some(MCP_SCOPE.to_owned()),
            workspace_root: Some(dir.path().to_string_lossy().into_owned()),
        },
        ..WebPanelContext::default()
    };
    bridge.set_mcp_context(
        &context,
        &McpEditorScope::Project(MCP_SCOPE.to_owned()),
        false,
        Some("primary"),
    );
    let (conn, upstream_addr, tasks) = conn_ui::RT.block_on(async {
        let server = TcpListener::bind("127.0.0.1:0").await.expect("conn server");
        let server_addr = server.local_addr().expect("conn server addr");
        let server_task = tokio::spawn(fake_conn_server(server));
        let (conn, mut events) = Connection::start(
            ServerConfig {
                http_base_url: url::Url::parse(&format!("http://{server_addr}")).expect("url"),
                credential: Credential::Bearer("conn-bearer".to_owned()),
            },
            &tokio::runtime::Handle::current(),
        );
        wait_connected(&mut events).await;
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.expect("upstream");
        let upstream_addr = upstream_listener.local_addr().expect("upstream addr");
        let upstream_task = tokio::spawn(upstream(upstream_listener));
        (conn, upstream_addr, vec![server_task, upstream_task])
    });
    let _ = conn_tx.send(Some(conn));
    Env {
        bridge,
        origin,
        actions,
        orbit,
        upstream: upstream_addr,
        tasks,
        _conn_tx: conn_tx,
        _store: guard,
        dir,
    }
}

impl Env {
    /// One request from the page at its mounted origin.
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .post(format!("{}{path}", self.bridge.url()))
            .bearer_auth(self.bridge.token())
            .json(&body);
        if let Some(origin) = &self.origin {
            request = request.header("Origin", origin);
        }
        let response = request.send().await.expect("bridge answer");
        let status = response.status().as_u16();
        (status, response.json().await.expect("JSON answer"))
    }

    /// Opens the events stream and reads until every needle arrived; `poke` runs once the
    /// stream is open.
    async fn events(&self, needles: &[&str], poke: impl FnOnce()) -> String {
        let port = self.bridge.port();
        let origin = self
            .origin
            .as_deref()
            .map(|o| format!("Origin: {o}\r\n"))
            .unwrap_or_default();
        let mut sse = TcpStream::connect(("127.0.0.1", port)).await.expect("sse");
        sse.write_all(
            format!(
                "GET /conn/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\n{origin}\r\n",
                self.bridge.token()
            )
            .as_bytes(),
        )
        .await
        .expect("sse request");
        let mut frames = String::new();
        read_until(&mut sse, &mut frames, "event: orbit.tasks.status").await;
        poke();
        for needle in needles {
            read_until(&mut sse, &mut frames, needle).await;
        }
        frames
    }
}

/// The source manifests of the four panels the Hub panel registry serves. The app bundle ships
/// none of them; each is registered at its instance address ([`registered_config`]).
const HOSTED_MANIFESTS: [(&str, &str); 4] = [
    (
        API_CLIENT_ADDON_ID,
        include_str!("../../../panels/api/conn-panel.json"),
    ),
    (
        PULL_REQUEST_ADDON_ID,
        include_str!("../../../panels/pull-request/conn-panel.json"),
    ),
    (
        LINKED_ITEMS_ADDON_ID,
        include_str!("../../../panels/linked-items/conn-panel.json"),
    ),
    (
        MCP_ADDON_ID,
        include_str!("../../../panels/mcp/conn-panel.json"),
    ),
];

fn hosted_manifest(id: &str) -> Value {
    let (_, source) = HOSTED_MANIFESTS
        .into_iter()
        .find(|(hosted, _)| *hosted == id)
        .unwrap_or_else(|| panic!("{id} is hosted"));
    let manifest: Value = serde_json::from_str(source).expect("source manifest");
    assert_eq!(manifest["id"], id, "source package id");
    manifest
}

/// The catalogue for a profile that registers each id in `ids` at `https://<id>.orbit.test/`
/// with its source manifest's capabilities and WebMCP flag, loaded as the app loads it.
fn registered_panels(ids: &[&str]) -> (tempfile::TempDir, Vec<crate::addons::PanelAddon>) {
    let temp = tempfile::tempdir().expect("panels");
    let _user = crate::addons::set_test_panels_dir(temp.path().join("no-user-panels"));
    let items: Vec<Value> = ids
        .iter()
        .map(|id| {
            let manifest = hosted_manifest(id);
            json!({
                "id": id, "driver": "orbit", "url": format!("https://{id}.orbit.test/"),
                "capabilities": manifest["capabilities"],
                "webmcp": manifest["webmcp"].as_bool().unwrap_or(false),
                "tools": manifest["tools"].as_array().cloned().unwrap_or_default(),
            })
        })
        .collect();
    let section =
        conn_desktop::orbit::parse_profile_panels(&json!({ "schema": 2, "items": items }))
            .expect("profile");
    let addons = crate::addons::load_profile_addons(Some(&section), &section.orbit_descriptors());
    (temp, addons)
}

/// One panel as the Hub panel registry serves it: the source package's manifest registered at
/// its instance address.
fn registered_config(id: &str) -> (tempfile::TempDir, WebPanelConfig) {
    let (temp, addons) = registered_panels(&[id]);
    let addon = addons
        .iter()
        .find(|addon| addon.manifest.id == id)
        .unwrap_or_else(|| panic!("{id} registered"));
    assert!(
        addon.synced && !addon.bundled && addon.root_dir.is_none(),
        "{id}: served from its registered address"
    );
    (temp, WebPanelConfig::for_addon(addon))
}

/// Mission Control as the profile registers it: the `orbit` panel with `api.send` and WebMCP.
/// Its source package lives outside this repository.
fn registered_mission_control_config() -> (tempfile::TempDir, WebPanelConfig) {
    let temp = tempfile::tempdir().expect("panels");
    let _user = crate::addons::set_test_panels_dir(temp.path().join("no-user-panels"));
    let section = conn_desktop::orbit::parse_profile_panels(&json!({ "schema": 2, "items": [{
        "id": MISSION_CONTROL_ADDON_ID, "driver": "orbit",
        "url": "https://mission-control.orbit.test/",
        "capabilities": [CAPABILITY_API_SEND], "webmcp": true,
    }]}))
    .expect("profile");
    let addons = crate::addons::load_profile_addons(Some(&section), &section.orbit_descriptors());
    let addon = addons
        .iter()
        .find(|addon| addon.manifest.id == MISSION_CONTROL_ADDON_ID)
        .expect("Mission Control registered");
    assert!(
        addon.synced && !addon.bundled && addon.root_dir.is_none(),
        "served from its registered address"
    );
    (temp, WebPanelConfig::for_addon(addon))
}

#[test]
fn without_registrations_no_hosted_panel_loads_from_a_packaged_copy() {
    let (_temp, addons) = registered_panels(&[]);
    for (id, _) in HOSTED_MANIFESTS {
        let addon = addons
            .iter()
            .find(|addon| addon.manifest.id == id)
            .unwrap_or_else(|| panic!("{id} keeps its place"));
        assert!(
            !addon.bundled && addon.root_dir.is_none() && addon.external_url().is_none(),
            "{id}: no packaged copy; the place waits for the registration"
        );
        assert!(addon.awaits_registration(), "{id}: offers Retry");
        assert!(
            WebPanelConfig::for_addon(addon)
                .bridge_config()
                .capabilities
                .is_empty(),
            "{id}: no bridge without a registration"
        );
    }
}

#[test]
fn the_four_registered_manifests_load_and_each_gets_the_bridge() {
    let ids = HOSTED_MANIFESTS.map(|(id, _)| id);
    let (_temp, addons) = registered_panels(&ids);
    for id in ids {
        let addon = addons
            .iter()
            .find(|addon| addon.manifest.id == id)
            .unwrap_or_else(|| panic!("{id} loads"));
        assert!(addon.synced && !addon.bundled, "{id}");
        assert_eq!(addon.root_dir, None, "{id}: no packaged files");
        assert_eq!(addon.manifest.capabilities, [CAPABILITY_API_SEND], "{id}");
        let config = WebPanelConfig::for_addon(addon);
        assert!(config.needs_bridge(), "{id}");
        let bridge = config.bridge_config();
        assert_eq!(
            bridge.capabilities,
            HashSet::from([CAPABILITY_API_SEND.to_owned()]),
            "{id}"
        );
        assert!(bridge.static_roots.is_empty(), "{id} serves no local files");
        assert_eq!(
            bridge.allowed_origins,
            HashSet::from([format!("https://{id}.orbit.test")]),
            "{id} answers only its registered origin"
        );
        assert!(
            !addon.preview_policy(None).scripts,
            "{id}: no agent scripts"
        );
    }
}

#[test]
fn registered_api_panel_smoke_sends_a_request_from_the_mac() {
    let (_temp, config) = registered_config(API_CLIENT_ADDON_ID);
    let env = start_env(&config);
    conn_ui::RT.block_on(async {
        let (status, answer) = env
            .post(
                "/api/send",
                json!({
                    "method": "GET", "url": format!("http://{}/smoke", env.upstream),
                    "headers": [], "body": null, "timeoutMs": 5000
                }),
            )
            .await;
        assert_eq!(status, 200, "{answer}");
        assert!(
            answer["body"]
                .as_str()
                .is_some_and(|b| b.contains("answer-42"))
        );
    });
}

#[test]
fn registered_mission_control_panel_smoke_streams_orbit_task_updates() {
    let (_temp, config) = registered_mission_control_config();
    let env = start_env(&config);
    conn_ui::RT.block_on(async {
        let orbit = env.orbit.clone();
        let frames = env
            .events(&["event: orbit.tasks.invalidation", "\"taskId\":7"], || {
                orbit.invalidate(TasksInvalidation::Task(7));
            })
            .await;
        assert!(frames.contains("text/event-stream"), "{frames}");
    });
}

#[test]
fn registered_pull_request_panel_smoke_reads_a_diff_page() {
    let (_temp, config) = registered_config(PULL_REQUEST_ADDON_ID);
    let env = start_env(&config);
    conn_ui::RT.block_on(async {
        let (status, answer) = env
            .post(
                "/conn/pull-requests/diff",
                json!({ "projectId": "project-1", "repository": "nckrtl/conn", "number": 715 }),
            )
            .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["result"]["patch"], DIFF_PATCH);
    });
}

#[test]
fn registered_linked_items_panel_smoke_links_a_pull_request() {
    let (_temp, config) = registered_config(LINKED_ITEMS_ADDON_ID);
    let env = start_env(&config);
    conn_ui::RT.block_on(async {
        let (status, answer) = env
            .post(
                "/conn/rpc",
                json!({
                    "method": "orchestration.dispatchCommand",
                    "payload": { "type": "thread.pull-request.link" }
                }),
            )
            .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["result"]["type"], "thread.pull-request.link");
    });
}

#[test]
fn registered_mcp_panel_smoke_lists_servers() {
    let (_temp, config) = registered_config(MCP_ADDON_ID);
    let env = start_env(&config);
    conn_ui::RT.block_on(async {
        let (status, answer) = env
            .post(
                "/mcp",
                json!({ "action": "servers", "projectKey": MCP_SCOPE }),
            )
            .await;
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["result"]["servers"][0]["id"], "fixture", "{answer}");
        assert!(!answer.to_string().contains("synthetic-secret-5150"));
    });
}

/// Persisted profile rows: older names alone get no bridge; next to `api.send` they get the
/// whole bridge (a Conn call, a host action and MCP all answer).
#[test]
fn persisted_profile_rows_get_the_bridge_only_with_the_switch() {
    let temp = tempfile::tempdir().expect("panels");
    let _user = crate::addons::set_test_panels_dir(temp.path().join("no-user-panels"));
    let mut with_switch = OLDER_NAMES.to_vec();
    with_switch.push(CAPABILITY_API_SEND);
    let rows = json!([
        { "id": "older-only", "driver": "orbit", "url": "https://older.example.test",
          "capabilities": OLDER_NAMES },
        { "id": "older-and-switch", "driver": "orbit", "url": "https://both.example.test",
          "capabilities": with_switch },
    ]);
    let section = conn_desktop::orbit::parse_profile_panels(&json!({ "schema": 2, "items": rows }))
        .expect("profile rows");
    let addons = crate::addons::load_profile_addons(Some(&section), &section.orbit_descriptors());
    let config = |id: &str| {
        WebPanelConfig::for_addon(
            addons
                .iter()
                .find(|addon| addon.manifest.id == id)
                .unwrap_or_else(|| panic!("{id} row loads")),
        )
    };
    let older = config("older-only");
    assert!(!older.needs_bridge());
    assert!(older.bridge_config().capabilities.is_empty());
    let (_, attach) = older.resolve_target_url(Some(("http://127.0.0.1:1", "tok")));
    assert!(!attach, "no token for older names alone");

    let env = start_env(&config("older-and-switch"));
    assert_eq!(env.origin.as_deref(), Some("https://both.example.test"));
    conn_ui::RT.block_on(async {
        let (_, rpc) = env
            .post("/conn/rpc", json!({ "method": "server.getConfig" }))
            .await;
        assert_eq!(rpc["result"]["fixture"], "server-config", "{rpc}");
        let (status, _) = env
            .post(
                "/conn/host-action",
                json!({ "action": "openPullRequestsInbox" }),
            )
            .await;
        assert_eq!(status, 200);
        let (_, servers) = env
            .post(
                "/mcp",
                json!({ "action": "servers", "projectKey": MCP_SCOPE }),
            )
            .await;
        assert_eq!(
            servers["result"]["servers"][0]["id"], "fixture",
            "{servers}"
        );
    });
    let mut env = env;
    assert_eq!(
        env.actions.try_recv().ok(),
        Some(HostPanelAction::OpenPullRequestsInbox)
    );
}
