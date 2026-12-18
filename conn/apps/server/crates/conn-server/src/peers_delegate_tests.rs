//! `delegate_task` to another Conn server, over HTTP between two real servers: the child there
//! keeps `delegatedFrom`, so its clients list it under the parent's subagents, for every
//! session Orbit holds for this Node there (an Orbit held session for an Orbit instance or a
//! task copy, the one-time-token session Orbit pairs for another Node, and an MCP client
//! session). Orbit authorizes every call: a stored link never does, and neither does a session
//! an earlier call read. A server from before the delegate launch refuses the task before it
//! starts anything.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize},
    },
};

use axum::{Router, response::IntoResponse, routing::any};
use conn_engine::Engine;
use serde_json::{Value, json};

use super::*;
use crate::{
    auth::{self, AuthStore, ClientInfo},
    http::AppState,
    orbit_link::{OrbitAccess, Transport},
    table::MethodTable,
};

const MODEL: &str = "claude-haiku-5-5";

/// One Conn server on loopback with `/mcp`, peer links and Linked environments on, a project,
/// and the fake `claudeAgent` provider.
struct Server {
    /// The state folder: a server opened on it again sees the same state.
    dir: PathBuf,
    http: tokio::task::JoinHandle<std::io::Result<()>>,
    url: String,
    environment: Arc<Environment>,
    engine: Arc<dyn Engine>,
    peers: Arc<PeerLinks>,
    mcp: Arc<conn_mcp::McpService>,
    project_id: String,
}

impl Server {
    async fn start(name: &str, label: &str, orbit: Option<OrbitAccess>) -> Self {
        let dir =
            std::env::temp_dir().join(format!("conn-delegate-{name}-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self::open(dir, label, orbit).await
    }

    /// A server on the state folder `dir`, with fresh peer links, as after a restart.
    async fn open(dir: PathBuf, label: &str, orbit: Option<OrbitAccess>) -> Self {
        let environment = Arc::new(
            Environment::load(&dir, Some(label.into()), dir.clone(), Default::default()).unwrap(),
        );
        let workspace = dir.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.to_string_lossy().into_owned();
        let mut config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![conn_engine::ProjectConfig {
            title: "P".into(),
            workspace_root: workspace.clone(),
        }];
        let fake: Arc<dyn conn_provider::Provider> =
            Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent"));
        config.provider_set = Some(conn_provider::ProviderSet::from(vec![fake]));
        let engine: Arc<dyn Engine> = Arc::new(conn_engine::SqliteEngine::open(config).unwrap());
        let peers = PeerLinks::with_orbit(environment.clone(), engine.clone(), orbit);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut deps = crate::methods::Deps {
            peers: Some(peers.clone()),
            environment: Some(environment.clone()),
            engine: Some(engine.clone()),
            ..Default::default()
        };
        let mcp = crate::routes::mcp::service(&deps, addr).unwrap();
        deps.mcp = Some(mcp.clone());
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: environment.auth.clone(),
            descriptor: environment.subscribe_descriptor(),
            engine: None,
            deps,
        };
        let http =
            tokio::spawn(async move { axum::serve(listener, crate::http::router(state)).await });
        Self {
            dir,
            http,
            url: format!("http://{addr}"),
            environment,
            engine,
            peers,
            mcp,
            project_id: conn_engine::SqliteEngine::project_id_for(&workspace),
        }
    }

    fn id(&self) -> String {
        self.environment.environment_id().to_owned()
    }

    /// Stops the server as it stops: remote task followers, then HTTP, then the engine. Its
    /// state folder stays for [`Self::open`].
    async fn stop(self) -> PathBuf {
        self.mcp.stop_remote_tasks().await;
        self.http.abort();
        let _ = self.http.await;
        self.engine.shutdown().await;
        self.dir
    }

    fn auth(&self) -> &Arc<AuthStore> {
        &self.environment.auth
    }

    /// A thread whose run is still going (the fake provider's `hang`), and an agent token for
    /// it, as its provider session would hold.
    async fn running_thread(&self) -> (String, String) {
        let launched = self
            .engine
            .launch_thread(json!({
                "commandId": "launch-parent", "threadId": "thread:parent",
                "projectId": self.project_id, "title": "Planner",
                "runtimeMode": "full-access", "interactionMode": "default",
                "modelSelection": {"instanceId": "claudeAgent", "model": MODEL},
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"messageId": "m", "text": "hang", "attachments": []},
            }))
            .await
            .unwrap();
        let thread = launched["projection"]["thread"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut turning = false;
        for _ in 0..500 {
            let projection = self
                .engine
                .get_thread_projection(conn_contract::ThreadId::from(thread.as_str()))
                .await
                .unwrap();
            turning = projection["providerTurns"]
                .as_array()
                .is_some_and(|turns| turns.iter().any(|t| t["status"] == "running"))
                && projection["thread"]["activeProviderThreadId"].is_string();
            if turning {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(turning, "no provider turn ran on {thread}");
        let entry = self
            .mcp
            .issue_thread_credential(conn_mcp::ThreadCredentialRequest {
                thread_id: thread.clone(),
                provider_instance_id: "claudeAgent".into(),
                preview: false,
                device: false,
                subagent: false,
            });
        let token = entry
            .authorization
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned();
        (thread, token)
    }

    /// A session the Orbit Gateway would hold here, made as Orbit makes it: its admin session
    /// (CLI-issued, labeled "Orbit Gateway") mints a pairing code over HTTP, and the code is
    /// spent. `body` is the mint's request body (`{"orbitHeld":true}` or `{}`).
    async fn orbit_session(&self, body: &str) -> auth::IssuedSession {
        let admin = self
            .auth()
            .issue_session(auth::SessionRequest {
                scopes: auth::STANDARD_SCOPES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                label: Some(crate::auth::ORBIT_GATEWAY_REGISTRATION_LABEL.into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token;
        let response = send_peer(
            HttpRequest::new(Method::POST, format!("{}/api/auth/pairing-token", self.url))
                .header("content-type", "application/json")
                .secret_header("authorization", "Bearer ", Secret::new(admin))
                .body(body.as_bytes().to_vec()),
        )
        .await
        .unwrap();
        assert_eq!(response.status, 200, "{}", response.text());
        let code = serde_json::from_str::<Value>(&response.text()).unwrap()["credential"]
            .as_str()
            .unwrap()
            .to_owned();
        self.auth()
            .exchange(&code, None, ClientInfo::default())
            .unwrap()
    }

    /// `delegate_task` from the agent holding `token`, over this server's `/mcp`.
    async fn delegate(&self, token: &str, there: &Server) -> Value {
        let arguments = json!({
            "task": "hang",
            "target": {"environmentId": there.id(), "providerInstanceId": "claudeAgent",
                "model": MODEL, "projectId": there.project_id},
        });
        mcp_call(&self.url, token, "delegate_task", arguments).await
    }

    /// The thread the parent's remote task follows there.
    async fn remote_child(&self, parent: &str) -> String {
        let projection = self
            .engine
            .get_thread_projection(conn_contract::ThreadId::from(parent))
            .await
            .unwrap();
        projection["subagents"][0]["remoteChild"]["threadId"]
            .as_str()
            .unwrap_or_else(|| panic!("no remote task: {}", projection["subagents"]))
            .to_owned()
    }

    /// `delegatedFrom` of `thread` here: in its projection, and in the shell row clients list.
    async fn delegated_from(&self, thread: &str) -> Value {
        let projection = self
            .engine
            .get_thread_projection(conn_contract::ThreadId::from(thread))
            .await
            .unwrap();
        let shell = self.engine.shell_snapshot().await.unwrap();
        let row = shell["threads"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == thread))
            .cloned()
            .unwrap_or_else(|| panic!("no shell row for {thread}: {shell}"));
        assert_eq!(row["delegatedFrom"], projection["thread"]["delegatedFrom"]);
        projection["thread"]["delegatedFrom"].clone()
    }
}

/// Exercise the HTTP route with a provider session and an outside client. The marker is
/// per request and narrows discovery only, even when both registrations share a token.
#[tokio::test(flavor = "current_thread")]
async fn codex_direct_listing_over_http() {
    let server = Server::start("codex-list", "Local", None).await;
    let agent = |thread_id: &str, subagent| {
        let entry = server
            .mcp
            .issue_thread_credential(conn_mcp::ThreadCredentialRequest {
                thread_id: thread_id.into(),
                provider_instance_id: "codex".into(),
                preview: false,
                device: false,
                subagent,
            });
        Secret::new(
            entry
                .authorization
                .strip_prefix("Bearer ")
                .unwrap()
                .to_owned(),
        )
    };
    let main = agent("main", false);
    let child = agent("child", true);
    let outside = Secret::new(
        server
            .auth()
            .issue_session(auth::SessionRequest {
                scopes: auth::STANDARD_SCOPES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                label: Some("Outside".into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token,
    );
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    let direct = ("t3-direct-tools", "1".to_owned());
    for (token, is_agent, subagent) in [
        (&main, true, false),
        (&child, true, true),
        (&outside, false, false),
    ] {
        let init = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}});
        let opened = send_peer(PeerLinks::mcp_request(&server.url, token, &init, &[]))
            .await
            .unwrap();
        let session = opened.header("mcp-session-id").unwrap().to_owned();
        let request = async |body: &Value, extra: &[(&'static str, String)]| {
            let mut headers = vec![("mcp-session-id", session.clone())];
            headers.extend_from_slice(extra);
            let reply = send_peer(PeerLinks::mcp_request(&server.url, token, body, &headers))
                .await
                .unwrap();
            assert_eq!(reply.status, 200);
            serde_json::from_str::<Value>(&reply.text()).unwrap()
        };
        let names = async |extra: &[(&'static str, String)]| {
            let reply = request(&list, extra).await;
            let mut names = reply["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let only = std::slice::from_ref(&direct);
        let marked = names(only).await;
        let ordinary = names(&[]).await;
        assert!(ordinary.iter().any(|name| name == "conn_environment_read"));
        assert_eq!(names(&[("t3-direct-tools", "0".into())]).await, ordinary);
        if !is_agent {
            assert_eq!(marked, ordinary);
            continue;
        }
        assert_eq!(marked, ["conn_thread_wait", "delegate_task"]);
        assert_eq!(ordinary.iter().any(|name| name == "device_list"), !subagent);
        assert_eq!(
            names(&[direct.clone(), ("t3-tool-exposure", "deferred".into())]).await,
            ["delegate_task"]
        );
        let call = |name: &str| {
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":name,"arguments":{}}})
        };
        ok(&request(&call("conn_environment_read"), only).await);
        if !subagent {
            continue;
        }
        let denied = request(&call("device_list"), only).await;
        assert_eq!(denied["error"]["code"], -32602);
        assert!(
            denied["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Only main threads")
        );
    }
    let invalid = Secret::new("invalid".to_owned());
    let denied = send_peer(PeerLinks::mcp_request(
        &server.url,
        &invalid,
        &list,
        &[direct],
    ))
    .await
    .unwrap();
    assert_eq!(denied.status, 401);
    server.engine.shutdown().await;
}

/// One `tools/call` on the `/mcp` at `url` with `token`, in a fresh MCP session. Returns the
/// JSON-RPC reply.
async fn mcp_call(url: &str, token: &str, tool: &str, arguments: Value) -> Value {
    let token = Secret::new(token.to_owned());
    let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
        "clientInfo": {"name": "test-agent", "version": "1"}}});
    let opened = send_peer(PeerLinks::mcp_request(url, &token, &initialize, &[]))
        .await
        .unwrap();
    assert_eq!(opened.status, 200, "{}", opened.text());
    let session = opened.header("mcp-session-id").unwrap().to_owned();
    let headers = [
        ("mcp-session-id", session),
        ("mcp-protocol-version", PROTOCOL_VERSION.to_owned()),
    ];
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}});
    let reply = send_peer(PeerLinks::mcp_request(url, &token, &call, &headers))
        .await
        .unwrap();
    assert_eq!(reply.status, 200, "{}", reply.text());
    serde_json::from_str(&response_json(&reply)).unwrap()
}

/// A tool call's structured result; panics on a refusal.
fn ok(reply: &Value) -> Value {
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    reply["result"]["structuredContent"].clone()
}

/// A refused tool call's code and message.
fn refusal(reply: &Value) -> (String, String) {
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let failure: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    (
        failure["code"].as_str().unwrap().to_owned(),
        failure["message"].as_str().unwrap().to_owned(),
    )
}

/// An Orbit Gateway that answers this Node's session read for `environment` with `token` at
/// `url`, as Orbit does for an Orbit instance, a task copy or a linked Node.
fn gateway(environment: String, url: String, token: String) -> OrbitAccess {
    let transport: Transport = Arc::new(move |_method, path| {
        let expected = format!(
            "/api/v1/conn/environments/{}/session",
            conn_support::ids::encode_component(&environment)
        );
        let answer = (path == expected).then(|| {
            json!({"data": {"environment_id": environment, "url": url, "pairing_id": 1,
                "token_type": "Bearer", "access_token": token,
                "expires_at": "2099-01-01T00:00:00.000Z"}, "meta": {}})
            .to_string()
        });
        Box::pin(async move {
            Ok(match answer {
                Some(body) => (200, body),
                None => (404, json!({"error": {"code": "not_found"}}).to_string()),
            })
        })
    });
    OrbitAccess::with_transport(transport)
}

/// The file an older version kept its manual peer links in. This server never reads it.
fn legacy_file(peers: &PeerLinks) -> PathBuf {
    peers.environment.state_dir.join("peer-links.json")
}

fn legacy_secrets(peers: &PeerLinks) -> PathBuf {
    peers.environment.state_dir.join("secrets")
}

/// Leaves an older version's full-access peer link to `there` on disk, its token `token` in
/// the secret store, as a link's pairing once stored it.
async fn store_link(peers: &Arc<PeerLinks>, there: &Server, token: &str) {
    let now = now_ms();
    let file = json!({"version": 1, "links": [{
        "environmentId": there.id(), "secretName": "peer-link-delegate", "label": "There",
        "urls": [there.url], "access": "full-access", "linkedAtMs": now,
        "expiresAtMs": now + 60 * 60 * 1000, "lastReachedAtMs": null, "lastError": null,
    }]});
    std::fs::write(legacy_file(peers), file.to_string()).unwrap();
    conn_support::secret_store::write(
        &legacy_secrets(peers),
        "peer-link-delegate",
        token.as_bytes(),
    )
    .unwrap();
}

/// Delegates from a running thread here to `there`, and checks the child there names that
/// thread as `delegatedFrom`, so it never shows in the main list.
async fn assert_child_is_a_subagent(here: &Server, token: &str, parent: &str, there: &Server) {
    let reply = here.delegate(token, there).await;
    let task = ok(&reply);
    assert!(task["taskId"].is_string(), "{reply}");
    let child = here.remote_child(parent).await;
    assert_eq!(
        there.delegated_from(&child).await,
        json!({"environmentId": here.id(), "threadId": parent, "title": "Planner"}),
    );
}

/// (a) An MCP client session made by a link's pairing, even when Orbit hands it out, is a
/// stored peer link's session: it no longer enters there (plan 227). The delegate is refused,
/// and nothing starts there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mcp_peer_link_session_from_orbit_is_refused_there() {
    let there = Server::start("link-there", "There", None).await;
    let link = there
        .auth()
        .issue_mcp_client_session(
            "Here",
            "full-access",
            true,
            ClientInfo::default(),
            auth::MCP_CLIENT_SESSION_TTL_MS,
        )
        .unwrap();
    let orbit = gateway(there.id(), there.url.clone(), link.token.clone());
    let here = Server::start("link-here", "Here", Some(orbit)).await;
    let (parent, token) = here.running_thread().await;
    assert_refused_there(&here, &token, &parent, &there).await;
}

/// The delegate from `parent` here to `there` is refused, and no thread starts there.
async fn assert_refused_there(here: &Server, token: &str, parent: &str, there: &Server) {
    let before = thread_ids(there).await;
    let reply = here.delegate(token, there).await;
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert_eq!(thread_ids(there).await, before, "a thread started there");
    let rows = subagents(here, parent).await;
    assert!(rows.as_array().is_none_or(|rows| rows.is_empty()), "{rows}");
}

/// A read-only held session there, from Orbit, on a server that has the delegate launch: the task
/// is refused for the session's access, never with the upgrade message, and nothing starts
/// there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_session_is_refused_for_access_not_version() {
    let there = Server::start("ro-there", "There", None).await;
    let held = there
        .orbit_session(r#"{"orbitHeld":true,"scopes":["orchestration:read"]}"#)
        .await;
    let orbit = gateway(there.id(), there.url.clone(), held.token.clone());
    let here = Server::start("ro-here", "Here", Some(orbit)).await;
    let (_, token) = here.running_thread().await;
    let before = there.engine.shell_snapshot().await.unwrap()["threads"].clone();
    let (code, message) = refusal(&here.delegate(&token, &there).await);
    assert_eq!(code, "capability_denied", "{message}");
    assert!(!message.contains("Update Conn"), "{message}");
    assert_eq!(
        there.engine.shell_snapshot().await.unwrap()["threads"],
        before,
        "a thread started there"
    );
}

/// (b) Orbit's held session (`orbitHeld`), read from the Gateway by the real resolver: for an
/// Orbit instance and for a task copy, both of which Orbit registers with an admin session
/// labeled "Orbit Gateway" (`t3-orbit-register`, a copy's `clone-register`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_orbit_held_delegate_is_a_subagent_there() {
    for kind in ["instance", "task-copy"] {
        let there = Server::start(&format!("held-{kind}"), kind, None).await;
        let held = there.orbit_session(r#"{"orbitHeld":true}"#).await;
        assert_eq!(held.principal.subject, auth::SUBJECT_ORBIT_HELD, "{kind}");
        let orbit = gateway(there.id(), there.url.clone(), held.token.clone());
        let here = Server::start(&format!("held-{kind}-here"), "Here", Some(orbit)).await;
        let (parent, token) = here.running_thread().await;
        assert_child_is_a_subagent(&here, &token, &parent, &there).await;
    }
}

/// (c) A session from a plain pairing code (subject `one-time-token`, no peer link), as the
/// old agent → beast/mini/nick links had, no longer enters there (plan 227), even when Orbit
/// hands it out: the delegate is refused, and nothing starts there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_one_time_token_session_from_orbit_is_refused_there() {
    let there = Server::start("ott-there", "Beast", None).await;
    let session = there.orbit_session("{}").await;
    assert_eq!(session.principal.subject, auth::SUBJECT_ONE_TIME_TOKEN);
    let orbit = gateway(there.id(), there.url.clone(), session.token.clone());
    let here = Server::start("ott-here", "Agent", Some(orbit)).await;
    let (parent, token) = here.running_thread().await;
    assert_refused_there(&here, &token, &parent, &there).await;
}

/// (d) A server from before the delegate launch has no such tool. `delegate_task` stops with an
/// upgrade message, and no launch of any kind went there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_without_the_marker_refuses_before_any_thread() {
    let called: Arc<Mutex<Vec<String>>> = Arc::default();
    let old = old_server(called.clone()).await;
    let orbit = gateway(OLD_ID.into(), old, "token".into());
    let here = Server::start("old-here", "Here", Some(orbit)).await;
    let (parent, token) = here.running_thread().await;
    let reply = mcp_call(
        &here.url,
        &token,
        "delegate_task",
        json!({"task": "hang", "target": {"environmentId": OLD_ID,
            "providerInstanceId": "claudeAgent", "model": MODEL, "projectId": "p"}}),
    )
    .await;
    let (code, message) = refusal(&reply);
    assert_eq!(code, "capability_denied");
    assert!(message.contains("Update Conn on"), "{message}");
    assert_eq!(
        *called.lock().unwrap(),
        [DELEGATE_LAUNCH],
        "the old server was asked to launch otherwise"
    );
    let projection = here
        .engine
        .get_thread_projection(conn_contract::ThreadId::from(parent.as_str()))
        .await
        .unwrap();
    assert!(
        projection["subagents"]
            .as_array()
            .is_none_or(|rows| rows.is_empty()),
        "{}",
        projection["subagents"]
    );
}

const OLD_ID: &str = "environment:old";
const DELEGATE_LAUNCH: &str = "delegate_task_launch";

/// A Conn server from before `delegate_task_launch`, as its `/mcp` answers: it opens sessions
/// and says a tool it does not have is "not found". Records each tool called.
async fn old_server(called: Arc<Mutex<Vec<String>>>) -> String {
    let descriptor = json!({
        "environmentId": OLD_ID, "label": "Old",
        "platform": {"os": "linux", "arch": "x64"}, "serverVersion": "0.7.0",
        "capabilities": {"mcpModeLimitHeader": true, "linkFence": true},
    });
    let router = Router::new()
        .route(
            "/.well-known/t3/environment",
            any(move || {
                let descriptor = descriptor.clone();
                async move { axum::Json(descriptor) }
            }),
        )
        .route(
            "/mcp",
            any(move |body: axum::body::Bytes| {
                let called = called.clone();
                async move {
                    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                    let reply = match request["method"].as_str() {
                        Some("initialize") => json!({"jsonrpc": "2.0", "id": 0, "result": {
                            "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
                            "serverInfo": {"name": "conn", "version": "0.7.0"}}}),
                        Some("tools/call") => {
                            let tool = request["params"]["name"].as_str().unwrap_or_default();
                            called.lock().unwrap().push(tool.to_owned());
                            json!({"jsonrpc": "2.0", "id": request["id"], "error": {
                                "code": -32602, "message": format!("Tool '{tool}' not found")}})
                        }
                        _ => return axum::http::StatusCode::ACCEPTED.into_response(),
                    };
                    ([("mcp-session-id", "old-session")], axum::Json(reply)).into_response()
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{addr}")
}

// ---- The held session read over real HTTP from a scripted Orbit Gateway ----

const HOLD_ID: &str = "0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6a";
const OTHER_HOLD_ID: &str = "0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6b";
/// A synthetic secret: it must never reach a reply, a log line or a stored error.
const CANARY: &str = "canary-SECRET-d1e9c3";

/// One scripted answer: status, body, and how long the Gateway waits before it.
type Answer = (u16, String, Duration);
type Script = Arc<dyn Fn(&str, usize) -> Answer + Send + Sync>;

/// An Orbit Gateway on loopback that answers each request from a script (by path and the
/// number of times that path was asked), and records every `(method, path)`. Reached through
/// the Server's own held-session transport (`held_transport`), over real HTTP.
struct ScriptedGateway {
    url: String,
    asked: Arc<Mutex<Vec<(String, String)>>>,
    script: Arc<Mutex<Script>>,
    /// The Node rows Orbit's directory lists (`GET /api/v1/nodes`).
    nodes: Arc<Mutex<Vec<Value>>>,
}

impl ScriptedGateway {
    async fn start() -> Self {
        let asked: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let script: Arc<Mutex<Script>> = Arc::new(Mutex::new(Arc::new(|path: &str, _| {
            (
                404,
                refused_json("resource.not_found", path),
                Duration::ZERO,
            )
        })));
        let nodes: Arc<Mutex<Vec<Value>>> = Arc::default();
        let (log, current, listed) = (asked.clone(), script.clone(), nodes.clone());
        let router = Router::new().fallback(any(move |request: axum::extract::Request| {
            let (log, current, listed) = (log.clone(), current.clone(), listed.clone());
            async move {
                let path = request.uri().path().to_owned();
                // The `/mcp` preflight lists Orbit's environments; that is not the session
                // read under test, so it gets its page and is not counted.
                if request.method() == axum::http::Method::GET
                    && matches!(path.as_str(), "/api/v1/nodes" | "/api/v1/instances")
                {
                    let rows = if path == "/api/v1/nodes" {
                        listed.lock().unwrap().clone()
                    } else {
                        Vec::new()
                    };
                    let page = json!({"data": rows, "meta": {"next_cursor": null}});
                    return axum::Json(page).into_response();
                }
                let n = {
                    let mut log = log.lock().unwrap();
                    let n = log.iter().filter(|(_, p)| *p == path).count();
                    log.push((request.method().to_string(), path.clone()));
                    n
                };
                let script = current.lock().unwrap().clone();
                let (status, body, delay) = script(&path, n);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    [("content-type", "application/json")],
                    body,
                )
                    .into_response()
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        Self {
            url: format!("http://{addr}"),
            asked,
            script,
            nodes,
        }
    }

    /// Lists `servers` in Orbit's directory as host Nodes, as `GET /api/v1/nodes` shows them.
    /// A directory row is not access.
    fn list(&self, servers: &[&Server]) {
        *self.nodes.lock().unwrap() = servers
            .iter()
            .map(|server| {
                let label = server.environment.label();
                json!({"name": label, "host": "10.44.0.9", "roles": [], "online": true,
                    "conn": {"environment_id": server.id(), "label": label,
                        "url": server.url, "is_primary_agent": false}})
            })
            .collect();
    }

    /// How many times the session on `environment` was read.
    fn session_reads(&self, environment: &str) -> usize {
        let path = session_path(environment);
        self.asked().iter().filter(|(_, p)| *p == path).count()
    }

    /// This Gateway as the Server reaches it: the held-session transport, never a proxy.
    fn orbit(&self) -> OrbitAccess {
        OrbitAccess {
            gateway: crate::orbit_link::Gateway::new(
                crate::orbit_link::held_transport(&self.url).unwrap(),
            ),
            configured: true,
        }
    }

    /// Replaces the script and forgets what was asked.
    fn script(&self, script: impl Fn(&str, usize) -> Answer + Send + Sync + 'static) {
        *self.script.lock().unwrap() = Arc::new(script);
        self.asked.lock().unwrap().clear();
    }

    fn asked(&self) -> Vec<(String, String)> {
        self.asked.lock().unwrap().clone()
    }

    /// Asserts only reads of the session and of the hold Operations went out: no pairing, no
    /// wake, no other route.
    fn assert_only_held_reads(&self, environment: &str) {
        let session = session_path(environment);
        for (method, path) in self.asked() {
            assert_eq!(method, "GET", "{path}");
            assert!(
                path == session || path.starts_with("/api/v1/operations/"),
                "an unexpected Gateway request: {method} {path}"
            );
        }
    }
}

fn session_path(environment: &str) -> String {
    format!(
        "/api/v1/conn/environments/{}/session",
        conn_support::ids::encode_component(environment)
    )
}

fn hold_path(id: &str) -> String {
    format!("/api/v1/operations/{id}")
}

fn now() -> Duration {
    Duration::ZERO
}

/// The held session as the deployed Gateway answers it.
fn held_session_json(environment: &str, url: &str, token: &str, expires_at: Value) -> String {
    json!({"data": {"environment_id": environment, "url": url, "token_type": "Bearer",
        "access_token": token, "expires_at": expires_at}})
    .to_string()
}

/// A `conn.session_hold` Operation as the deployed Gateway sends it: every field, a UUID id,
/// `error_code`, and the Operation's own `error` text (which holds the canary: it must never
/// be read).
fn hold_json(id: &str, kind: &str, status: &str, error_code: Option<&str>) -> String {
    let running = matches!(status, "queued" | "running");
    json!({"data": {
        "id": id, "node": "dev", "kind": kind,
        "input": {"held_id": 3, "instance_id": 21, "consumer": "node:here"},
        "status": status,
        "result": if status == "succeeded" {
            json!({"instance_id": 21, "consumer": "node:here", "session_id": OTHER_HOLD_ID})
        } else {
            Value::Null
        },
        "error": error_code.map(|_| format!("failed: {CANARY}")),
        "error_code": error_code,
        "created_at": "2026-12-01T00:00:00+00:00",
        "finished_at": if running { Value::Null } else { json!("2026-12-01T00:00:01+00:00") },
        "poll_after_seconds": if running { json!(1) } else { Value::Null },
        "progress": []
    }})
    .to_string()
}

fn refused_json(code: &str, detail: &str) -> String {
    json!({"error": {"code": code, "message": format!("{CANARY} {detail}")}}).to_string()
}

/// The shell's thread ids: a delegate that was refused started nothing.
async fn thread_ids(server: &Server) -> Value {
    server.engine.shell_snapshot().await.unwrap()["threads"].clone()
}

/// A held session issued through a pending hold Operation, read over real HTTP: `409
/// conn.session_pending`, then `202` with the Operation, followed by its UUID to success,
/// then read again. The delegate goes through. The next delegate reads Orbit again and uses
/// the session Orbit holds now, never the one revoked there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_held_session_is_followed_over_http_and_delegates() {
    let there = Server::start("hold-http-there", "There", None).await;
    let first = there.orbit_session(r#"{"orbitHeld":true}"#).await.token;
    let second = there.orbit_session(r#"{"orbitHeld":true}"#).await.token;
    let gateway = ScriptedGateway::start().await;
    let (id, url) = (there.id(), there.url.clone());
    let (session, hold) = (session_path(&id), hold_path(HOLD_ID));
    {
        let (id, url, first, second) = (id.clone(), url.clone(), first.clone(), second.clone());
        let (session, hold) = (session.clone(), hold.clone());
        gateway.script(move |path, n| {
            let answer = |status, body| (status, body, now());
            if path == session {
                return match n {
                    0 => answer(409, refused_json("conn.session_pending", "read again")),
                    1 => answer(
                        202,
                        hold_json(HOLD_ID, "conn.session_hold", "running", None),
                    ),
                    2 => answer(200, held_session_json(&id, &url, &first, Value::Null)),
                    _ => answer(200, held_session_json(&id, &url, &second, Value::Null)),
                };
            }
            assert_eq!(path, hold, "only the started Operation is followed");
            match n {
                0 => answer(
                    200,
                    hold_json(HOLD_ID, "conn.session_hold", "running", None),
                ),
                _ => answer(
                    200,
                    hold_json(HOLD_ID, "conn.session_hold", "succeeded", None),
                ),
            }
        });
    }
    let here = Server::start("hold-http-here", "Here", Some(gateway.orbit())).await;
    let (parent, token) = here.running_thread().await;
    let started = std::time::Instant::now();
    assert_child_is_a_subagent(&here, &token, &parent, &there).await;
    let took = started.elapsed();
    // The delegate's own reads come first; the task's follower reads Orbit for each of its
    // calls after the delegate returned, so later requests are not counted.
    let paths: Vec<String> = gateway.asked().into_iter().map(|(_, p)| p).collect();
    assert_eq!(
        paths.get(..5),
        Some(
            &[
                session.clone(),
                session.clone(),
                hold.clone(),
                hold.clone(),
                session.clone()
            ][..]
        ),
        "{paths:?}"
    );
    // 2 s after the pending 409, then 1 s and 1 s of `poll_after_seconds`.
    assert!(took >= Duration::from_secs(4), "{took:?}");
    assert!(took < Duration::from_secs(30), "{took:?}");
    gateway.assert_only_held_reads(&id);

    // Revoked there: the next delegate reads Orbit again, which now holds the second session.
    there
        .auth()
        .logout(&first)
        .unwrap()
        .expect("a live session");
    let reads = |gateway: &ScriptedGateway| {
        gateway
            .asked()
            .iter()
            .filter(|(_, p)| *p == session)
            .count()
    };
    let mark = reads(&gateway);
    let reply = here.delegate(&token, &there).await;
    assert!(ok(&reply)["taskId"].is_string(), "{reply}");
    assert!(reads(&gateway) > mark, "the delegate did not read Orbit");
    gateway.assert_only_held_reads(&id);
    let text = reply.to_string();
    assert!(!text.contains(&first) && !text.contains(CANARY), "{text}");
}

/// Every terminal answer refuses the delegate, typed and in our words, after exactly the
/// requests it takes: no retry but `conn.session_pending`, no wake, no pairing, nothing
/// started there, no bearer sent, no canary shown, nothing kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_session_refusals_end_the_delegate_over_http() {
    let there = Server::start("hold-refuse-there", "There", None).await;
    let held = there.orbit_session(r#"{"orbitHeld":true}"#).await.token;
    let gateway = ScriptedGateway::start().await;
    let here = Server::start("hold-refuse-here", "Here", Some(gateway.orbit())).await;
    let (_, token) = here.running_thread().await;
    let (id, url) = (there.id(), there.url.clone());
    let session = session_path(&id);
    let hold = hold_path(HOLD_ID);
    let ended = conn_support::time::iso_from_ms(now_ms() - 1_000);

    type Case = (
        &'static str,
        Box<dyn Fn(&str, usize) -> (u16, String) + Send + Sync>,
        usize,
        &'static str,
        &'static str,
    );
    let started = {
        let session = session.clone();
        move |path: &str, then: Box<dyn Fn(usize) -> (u16, String) + Send + Sync>| {
            let session = session.clone();
            let path = path.to_owned();
            Box::new(move |asked: &str, n: usize| {
                if asked == session && n == 0 {
                    (
                        202,
                        hold_json(HOLD_ID, "conn.session_hold", "running", None),
                    )
                } else {
                    assert_eq!(asked, path);
                    then(n)
                }
            }) as Box<dyn Fn(&str, usize) -> (u16, String) + Send + Sync>
        }
    };
    let only = |status: u16, body: String| {
        Box::new(move |_: &str, _: usize| (status, body.clone()))
            as Box<dyn Fn(&str, usize) -> (u16, String) + Send + Sync>
    };
    let cases: Vec<Case> = vec![
        (
            "403 node access",
            only(403, refused_json("node_access.required", "no access")),
            1,
            "capability_denied",
            "node access",
        ),
        (
            "a distinct 409 is not retried",
            only(
                409,
                refused_json("conn.environment_unavailable", "destroying"),
            ),
            1,
            "orchestration_error",
            "not available",
        ),
        (
            "502",
            only(502, refused_json("conn.session_failed", "upstream")),
            1,
            "orchestration_error",
            "could not open a session",
        ),
        (
            "cancelled Operation",
            started(
                &hold,
                Box::new(|_| {
                    (
                        200,
                        hold_json(HOLD_ID, "conn.session_hold", "cancelled", None),
                    )
                }),
            ),
            2,
            "orchestration_error",
            "was cancelled",
        ),
        (
            "failed Operation, asleep: no implicit wake",
            started(
                &hold,
                Box::new(|_| {
                    (
                        200,
                        hold_json(
                            HOLD_ID,
                            "conn.session_hold",
                            "failed",
                            Some("conn.environment_asleep"),
                        ),
                    )
                }),
            ),
            2,
            "orchestration_error",
            "asleep",
        ),
        (
            "access revoked while the Operation runs",
            started(
                &hold,
                Box::new(|_| (403, refused_json("node_access.required", "revoked"))),
            ),
            2,
            "capability_denied",
            "node access",
        ),
        (
            "202 of another kind",
            only(202, hold_json(HOLD_ID, "instance.wake", "running", None)),
            1,
            "orchestration_error",
            "cannot use",
        ),
        (
            "another Operation shown",
            started(
                &hold,
                Box::new(|_| {
                    (
                        200,
                        hold_json(OTHER_HOLD_ID, "conn.session_hold", "running", None),
                    )
                }),
            ),
            2,
            "orchestration_error",
            "cannot use",
        ),
        (
            "a session for another environment",
            only(
                200,
                held_session_json("environment:else", &url, &held, Value::Null),
            ),
            1,
            "orchestration_error",
            "another environment",
        ),
        (
            "a session that expired during issuance",
            only(200, held_session_json(&id, &url, &held, json!(ended))),
            1,
            "orchestration_error",
            "ended before it was used",
        ),
        (
            "a destination that answers as another server",
            only(200, held_session_json(&id, &here.url, &held, Value::Null)),
            1,
            "orchestration_error",
            "answers as",
        ),
        (
            "a malformed bearer carrying the canary",
            only(
                200,
                held_session_json(&id, &url, &format!("{CANARY} x"), Value::Null),
            ),
            1,
            "orchestration_error",
            "cannot use",
        ),
        (
            "a held body under status 500",
            only(500, held_session_json(&id, &url, CANARY, Value::Null)),
            1,
            "orchestration_error",
            "cannot use",
        ),
        (
            "a truncated body",
            only(200, format!("{{\"data\": {{\"access_token\": \"{CANARY}")),
            1,
            "orchestration_error",
            "cannot use",
        ),
    ];
    let before = thread_ids(&there).await;
    for (name, answer, requests, code, words) in cases {
        let answer = Arc::new(answer);
        gateway.script(move |path, n| {
            let (status, body) = answer(path, n);
            (status, body, now())
        });
        let (refused, message) = refusal(&here.delegate(&token, &there).await);
        assert_eq!(refused, code, "{name}: {message}");
        assert!(message.contains(words), "{name}: {message}");
        assert!(
            !message.contains(CANARY) && !message.contains(&held),
            "{name}: {message}"
        );
        assert_eq!(
            gateway.asked().len(),
            requests,
            "{name}: {:?}",
            gateway.asked()
        );
        gateway.assert_only_held_reads(&id);
        assert!(
            crate::lock(&here.peers.fetching).is_empty(),
            "{name}: slot left"
        );
    }
    assert_eq!(
        thread_ids(&there).await,
        before,
        "a refused delegate started a thread"
    );
    // Nothing from outside reached what this server stores.
    let stored = std::fs::read_to_string(legacy_file(&here.peers)).unwrap_or_default();
    assert!(
        !stored.contains(CANARY) && !stored.contains(&held),
        "{stored}"
    );
}

/// One deadline per caller over real HTTP: a repeated `409 conn.session_pending` and a hanging
/// Gateway end at a caller's shorter limit; callers share one read; a waiter whose leader ran
/// out of its own shorter time reads again; and when every caller goes away the in-flight
/// slot goes too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_session_deadlines_and_sharing_over_http() {
    let there = Server::start("hold-time-there", "There", None).await;
    let held = there.orbit_session(r#"{"orbitHeld":true}"#).await.token;
    let gateway = ScriptedGateway::start().await;
    let here = Server::start("hold-time-here", "Here", Some(gateway.orbit())).await;
    let peers = here.peers.clone();
    let (id, url) = (there.id(), there.url.clone());
    let session = session_path(&id);

    // Pending forever, with a 5 s caller limit: reads at 0, 2 and 4 s, then out of time.
    gateway.script(|_, _| (409, refused_json("conn.session_pending", "again"), now()));
    let started = std::time::Instant::now();
    let error = peers
        .orbit_session_within(&id, None, Some(Duration::from_secs(5)))
        .await
        .err()
        .expect("out of time");
    let took = started.elapsed();
    assert!(error.message.contains("in time"), "{}", error.message);
    assert_eq!(gateway.asked().len(), 3, "{:?}", gateway.asked());
    assert!(
        took >= Duration::from_secs(4) && took <= Duration::from_millis(5_500),
        "{took:?}"
    );

    // A Gateway that does not answer: the request is cut at the caller's limit.
    gateway.script(|_, _| (200, String::new(), Duration::from_secs(30)));
    let started = std::time::Instant::now();
    let error = peers
        .orbit_session_within(&id, None, Some(Duration::from_secs(1)))
        .await
        .err()
        .expect("out of time");
    assert!(error.message.contains("in time"), "{}", error.message);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(crate::lock(&peers.fetching).is_empty());

    // Concurrent callers share one read through the Operation.
    {
        let (id, url, held, session) = (id.clone(), url.clone(), held.clone(), session.clone());
        gateway.script(move |path, n| {
            if path == session && n == 0 {
                (
                    202,
                    hold_json(HOLD_ID, "conn.session_hold", "running", None),
                    now(),
                )
            } else if path == session {
                (200, held_session_json(&id, &url, &held, Value::Null), now())
            } else {
                (
                    200,
                    hold_json(HOLD_ID, "conn.session_hold", "succeeded", None),
                    now(),
                )
            }
        });
    }
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let (peers, id) = (peers.clone(), id.clone());
        set.spawn(async move { peers.resolve(&id).await.map(|r| r.token) });
    }
    while let Some(done) = set.join_next().await {
        assert_eq!(done.unwrap().unwrap(), Secret::new(held.clone()));
    }
    assert_eq!(gateway.asked().len(), 3, "{:?}", gateway.asked());
    assert!(crate::lock(&peers.fetching).is_empty());
    peers.forget_orbit(&id);

    // A leader with a 1 s limit runs out; its waiter, with its own time left, reads again.
    {
        let (id, url, held) = (id.clone(), url.clone(), held.clone());
        gateway.script(move |_, n| {
            let delay = if n == 0 {
                Duration::from_secs(3)
            } else {
                now()
            };
            (200, held_session_json(&id, &url, &held, Value::Null), delay)
        });
    }
    let leader = {
        let (peers, id) = (peers.clone(), id.clone());
        tokio::spawn(async move {
            peers
                .orbit_session_within(&id, None, Some(Duration::from_secs(1)))
                .await
                .map(|r| r.token)
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let waiter = {
        let (peers, id) = (peers.clone(), id.clone());
        tokio::spawn(async move { peers.orbit_session(&id, None).await.map(|r| r.token) })
    };
    let leader = leader.await.unwrap().unwrap_err();
    assert!(leader.message.contains("in time"), "{}", leader.message);
    assert_eq!(waiter.await.unwrap().unwrap(), Secret::new(held.clone()));
    assert_eq!(gateway.asked().len(), 2, "{:?}", gateway.asked());
    peers.forget_orbit(&id);

    // Every caller goes away mid-read: the slot goes with the last one, and a later call
    // reads afresh.
    gateway.script(|_, _| (200, String::new(), Duration::from_secs(30)));
    let callers: Vec<_> = (0..3)
        .map(|_| {
            let (peers, id) = (peers.clone(), id.clone());
            tokio::spawn(async move { peers.resolve(&id).await.is_ok() })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !crate::lock(&peers.fetching).is_empty(),
        "no read in flight"
    );
    for caller in &callers {
        caller.abort();
    }
    for caller in callers {
        assert!(caller.await.unwrap_err().is_cancelled());
    }
    assert!(
        crate::lock(&peers.fetching).is_empty(),
        "the last caller left its slot"
    );
    {
        let (id, url, held) = (id.clone(), url.clone(), held.clone());
        gateway.script(move |_, _| (200, held_session_json(&id, &url, &held, Value::Null), now()));
    }
    assert_eq!(
        peers.resolve(&id).await.unwrap().token,
        Secret::new(held.clone())
    );
    assert_eq!(gateway.asked().len(), 1);
    gateway.assert_only_held_reads(&id);
}

// ---- Orbit authorizes every outbound call (Phase 2B-4) ----

/// A node-access refusal from Orbit, carrying the canary.
fn node_access_refused() -> Answer {
    (
        403,
        refused_json("node_access.required", "no node access"),
        now(),
    )
}

/// A forwarded call to `there` from the parent thread here, as a delegate's follower makes it.
fn forwarded(
    here: &Server,
    parent: &str,
    there: &Server,
    tool: &str,
    arguments: Value,
) -> PeerCall {
    let Value::Object(arguments) = arguments else {
        panic!("arguments are an object");
    };
    PeerCall {
        environment_id: there.id(),
        tool: tool.into(),
        arguments,
        limits: conn_mcp::PeerLimits {
            runtime_mode: "full-access".into(),
            interaction_mode: "default".into(),
        },
        sender: Some(conn_mcp::PeerSender {
            environment_id: here.id(),
            thread_id: parent.into(),
            title: "Planner".into(),
        }),
    }
}

/// The parent's subagent rows here.
async fn subagents(server: &Server, parent: &str) -> Value {
    server
        .engine
        .get_thread_projection(conn_contract::ThreadId::from(parent))
        .await
        .unwrap()["subagents"]
        .clone()
}

/// A saved full-access link to a live environment never authorizes work there: Orbit's held
/// session is read for every call, and its refusal ends the call before anything reaches the
/// target. A session an earlier call read does not outlive Orbit's grant either.
///
/// Both defects are checked on their own and reported together, so one cannot mask the other:
/// - saved-link bypass: Orbit refuses node access, yet the delegate starts a real child there
///   through the saved link, and Orbit's session is never read;
/// - warm-session withdrawal: after one call through Orbit's held session, Orbit withdraws
///   access while the target still takes that bearer, yet later calls go through without
///   reading Orbit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_link_cannot_bypass_hub_denial() {
    let mut defects: Vec<String> = Vec::new();
    let there = Server::start("bypass-there", "There", None).await;
    // A synthetic full-access credential, as a link's pairing saves it.
    let saved = there
        .auth()
        .issue_mcp_client_session(
            "Here",
            "full-access",
            true,
            ClientInfo::default(),
            auth::MCP_CLIENT_SESSION_TTL_MS,
        )
        .unwrap()
        .token;
    let warm = Server::start("bypass-warm", "Warm", None).await;
    let held = warm.orbit_session(r#"{"orbitHeld":true}"#).await.token;
    let gateway = ScriptedGateway::start().await;
    let withdrawn = Arc::new(AtomicBool::new(false));
    {
        let (denied, granted) = (session_path(&there.id()), session_path(&warm.id()));
        let (warm_id, warm_url, held, withdrawn) =
            (warm.id(), warm.url.clone(), held.clone(), withdrawn.clone());
        gateway.script(move |path, _| {
            if path == denied {
                return node_access_refused();
            }
            assert_eq!(path, granted, "an unexpected Gateway request");
            if withdrawn.load(std::sync::atomic::Ordering::SeqCst) {
                return node_access_refused();
            }
            (
                200,
                held_session_json(&warm_id, &warm_url, &held, Value::Null),
                now(),
            )
        });
    }
    // The directory lists both: a directory row is not access.
    gateway.list(&[&there, &warm]);
    let here = Server::start("bypass-here", "Here", Some(gateway.orbit())).await;
    gateway.list(&[&there, &warm]);
    store_link(&here.peers, &there, &saved).await;
    let stored = std::fs::read_to_string(legacy_file(&here.peers)).unwrap();
    let (parent, token) = here.running_thread().await;

    // ---- Cold: the saved link to a target Orbit refuses.
    let before = thread_ids(&there).await;
    let reply = here.delegate(&token, &there).await;
    let reads = gateway.session_reads(&there.id());
    let after = thread_ids(&there).await;
    let refused = reply["result"]["isError"] == true;
    if !refused || reads != 1 || after != before {
        defects.push(format!(
            "saved-link bypass: the delegate {}; Orbit's session on the target was read {reads} time(s), want 1; threads there before {before}, after {after}",
            if refused {
                "was refused"
            } else {
                "started a remote child through the saved link"
            },
        ));
    } else {
        let (code, message) = refusal(&reply);
        if code != "capability_denied" || !message.contains("node access") {
            defects.push(format!("saved-link refusal: {code}: {message}"));
        }
    }
    let rows = subagents(&here, &parent).await;
    if !rows.as_array().is_none_or(|rows| rows.is_empty()) {
        defects.push(format!(
            "saved-link bypass: the parent has subagents {rows}"
        ));
    }
    if std::fs::read_to_string(legacy_file(&here.peers)).unwrap() != stored {
        defects.push("the saved link's row changed".into());
    }
    let secret =
        conn_support::secret_store::read(&legacy_secrets(&here.peers), "peer-link-delegate")
            .unwrap();
    if secret.as_deref() != Some(saved.as_bytes()) {
        defects.push("the saved link's secret changed".into());
    }
    let text = reply.to_string();
    if text.contains(CANARY) || text.contains(&saved) {
        defects.push(format!("the refusal leaked: {text}"));
    }

    // ---- Local work stays local: an untargeted tool, or one aimed at this environment, reads
    // nothing from Orbit.
    let mark = gateway.asked().len();
    ok(&mcp_call(&here.url, &token, "conn_environment_read", json!({})).await);
    ok(&mcp_call(
        &here.url,
        &token,
        "conn_environment_read",
        json!({"environmentId": here.id()}),
    )
    .await);
    assert_eq!(gateway.asked().len(), mark, "local work asked Orbit");

    // ---- Warm: one forwarded call through Orbit's held session, then Orbit withdraws access
    // while the target still takes that bearer.
    let read = |tool: &str| forwarded(&here, &parent, &warm, tool, json!({}));
    here.peers
        .call(read("conn_environment_read"))
        .await
        .expect("a call Orbit authorizes goes through");
    assert_eq!(gateway.session_reads(&warm.id()), 1);
    withdrawn.store(true, std::sync::atomic::Ordering::SeqCst);
    ok(&mcp_call(&warm.url, &held, "conn_environment_read", json!({})).await);
    let mut through = 0;
    for _ in 0..3 {
        match here.peers.call(read("conn_environment_read")).await {
            Ok(_) => through += 1,
            Err(failure) if failure.code == "capability_denied" => {
                if failure.message.contains(CANARY) || failure.message.contains(&held) {
                    defects.push(format!("the refusal leaked: {}", failure.message));
                }
            }
            Err(failure) => defects.push(format!(
                "warm-session withdrawal: refused as {}: {}",
                failure.code, failure.message
            )),
        }
    }
    let reads = gateway.session_reads(&warm.id());
    if through > 0 || reads != 4 {
        defects.push(format!(
            "warm-session withdrawal: {through} of 3 calls after withdrawal went through; Orbit's session was read {} time(s) after withdrawal, want 3",
            reads.saturating_sub(1)
        ));
    }
    // A delegate after withdrawal starts nothing there either.
    let before = thread_ids(&warm).await;
    let reply = here.delegate(&token, &warm).await;
    let refused = reply["result"]["isError"] == true
        && refusal(&reply).0 == "capability_denied"
        && thread_ids(&warm).await == before;
    if !refused {
        defects.push(format!(
            "warm-session withdrawal: a delegate after withdrawal was not refused: {reply}"
        ));
    }
    let rows = subagents(&here, &parent).await;
    if !rows.as_array().is_none_or(|rows| rows.is_empty()) {
        defects.push(format!("the parent has subagents {rows}"));
    }
    let held_reads = [session_path(&there.id()), session_path(&warm.id())];
    for (method, path) in gateway.asked() {
        assert!(
            method == "GET" && held_reads.contains(&path),
            "an unexpected Gateway request: {method} {path}"
        );
    }
    assert!(defects.is_empty(), "{}", defects.join("\n"));
}

/// Open remote work after a restart: the follower reads Orbit again with fresh peer links. A
/// transient Orbit failure is retried; a node-access refusal fails the parent's task once,
/// with its reason, starts nothing there and never interrupts the child, which keeps running.
/// A later restart skips the settled task: it reads nothing from Orbit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_task_rechecks_orbit_after_a_restart() {
    let there = Server::start("restart-there", "There", None).await;
    let held = there.orbit_session(r#"{"orbitHeld":true}"#).await.token;
    let gateway = ScriptedGateway::start().await;
    {
        let (id, url, held) = (there.id(), there.url.clone(), held.clone());
        gateway.script(move |_, _| (200, held_session_json(&id, &url, &held, Value::Null), now()));
    }
    let here = Server::start("restart-here", "Here", Some(gateway.orbit())).await;
    let here_id = here.id();
    let (parent, token) = here.running_thread().await;
    assert_child_is_a_subagent(&here, &token, &parent, &there).await;
    let child = here.remote_child(&parent).await;
    let dir = here.stop().await;
    let threads = thread_ids(&there).await;

    // Withdrawn while this server was down; the first read after the restart fails on the
    // way (502), the next is refused.
    let reads = Arc::new(AtomicUsize::new(0));
    {
        let reads = reads.clone();
        gateway.script(move |_, _| {
            if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                (502, refused_json("conn.session_failed", "upstream"), now())
            } else {
                node_access_refused()
            }
        });
    }
    let here = Server::open(dir, "Here", Some(gateway.orbit())).await;
    assert_eq!(here.id(), here_id, "the same state");
    here.mcp.start_remote_tasks();
    let mut rows = Value::Null;
    for _ in 0..300 {
        rows = subagents(&here, &parent).await;
        if rows[0]["result"].is_string() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(rows.as_array().map(Vec::len), Some(1), "{rows}");
    let row = &rows[0];
    assert_eq!(row["status"], "failed", "{row}");
    let result = row["result"].as_str().unwrap_or_default();
    assert!(result.contains("node access"), "{row}");
    assert!(!result.contains(CANARY) && !result.contains(&held), "{row}");
    assert!(
        gateway.session_reads(&there.id()) >= 2,
        "{:?}",
        gateway.asked()
    );
    gateway.assert_only_held_reads(&there.id());
    // Nothing started there, and the child there was not interrupted: it still runs.
    assert_eq!(thread_ids(&there).await, threads);
    let projection = there
        .engine
        .get_thread_projection(conn_contract::ThreadId::from(child.as_str()))
        .await
        .unwrap();
    assert!(
        projection["providerTurns"]
            .as_array()
            .is_some_and(|turns| turns.iter().any(|t| t["status"] == "running")),
        "the child there stopped: {}",
        projection["providerTurns"]
    );

    // Another restart: the settled task is skipped and Orbit is not asked.
    let dir = here.stop().await;
    gateway.script(|_, _| node_access_refused());
    let here = Server::open(dir, "Here", Some(gateway.orbit())).await;
    here.mcp.start_remote_tasks();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(
        gateway.session_reads(&there.id()),
        0,
        "{:?}",
        gateway.asked()
    );
    assert_eq!(subagents(&here, &parent).await, rows);
}
