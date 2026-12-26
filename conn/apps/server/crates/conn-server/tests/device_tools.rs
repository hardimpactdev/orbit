//! The device tools and the command `device_open` returns, through the real `/mcp` service, engine
//! host, router and `conn-server` binary. Only the Orbit-services door of the Instance's host is a
//! fixture: a local HTTP server that checks the credential, reads each body as the real door does
//! (`crates/ai-forwarder/src/devices.rs` at the repository root) and records it. No Hub, Mac or
//! provider runs.

#![expect(clippy::unwrap_used, reason = "integration test harness")]

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as RoutePath, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use conn_devices::{Devices, MacAccess};
use conn_engine::{
    Engine, EngineConfig, EngineHost, ProjectConfig, SqliteEngine, ThreadClose, fake::FakeProvider,
};
use conn_hub_api::contract::device_relay::Request;
use conn_mcp::{Caller, ClientCaller, McpService, ThreadCredentialRequest};
use conn_server::{
    AppState,
    auth::AuthStore,
    environment::Environment,
    feature_ports::ServerFeatures,
    host::{EngineHooks, Host},
    methods::{Deps, terminal, vcs::VcsShared},
    router,
    routes::mcp,
    table::MethodTable,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify};

/// The Instance's credential. It must reach the door and nothing else.
const CREDENTIAL: &str = "synthetic-instance-credential";
/// What a door or Hub error could quote. It must never reach an agent.
const LEAK: &str = "synthetic-hub-token-at-10.44.0.9";

// ---------------------------------------------------------------- the door

#[derive(Default)]
struct DoorState {
    /// Each Mac's platforms, by name, in the Hub's order.
    macs: Vec<(String, Value)>,
    devices: HashMap<String, Vec<Value>>,
    /// The status and code the Hub refuses each operation on a Mac with.
    refused: HashMap<String, (u16, &'static str)>,
    sessions: HashMap<String, String>,
    opened: usize,
    listed: usize,
    /// Every operation that came, with its Mac.
    asked: Vec<(String, Value)>,
    /// While set, opening a session waits for it.
    hold: Option<Arc<Notify>>,
    /// The next device list after a session opened answers this.
    after_boot: Option<(u16, &'static str)>,
    /// While set, the Hub gives no answer for a close.
    close_fails: bool,
}

#[derive(Clone, Default)]
struct Door(Arc<Mutex<DoorState>>);

fn door_error(status: u16, code: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        Json(json!({ "error": { "code": code, "message": LEAK } })),
    )
        .into_response()
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .is_some_and(|v| *v == *format!("Bearer {CREDENTIAL}"))
}

async fn door_nodes(State(door): State<Door>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return door_error(401, "invalid_model_key");
    }
    let mut door = door.0.lock().unwrap();
    door.listed += 1;
    let nodes: Vec<Value> = door
        .macs
        .iter()
        .map(|(name, platforms)| json!({ "name": name, "platforms": platforms }))
        .collect();
    Json(json!({ "data": { "nodes": nodes } })).into_response()
}

async fn door_operation(
    State(door): State<Door>,
    RoutePath(mac): RoutePath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers) {
        return door_error(401, "invalid_model_key");
    }
    let Ok(request) = serde_json::from_slice::<Request>(&body) else {
        return door_error(400, "devices.request_invalid");
    };
    let hold = {
        let mut state = door.0.lock().unwrap();
        state
            .asked
            .push((mac.clone(), serde_json::from_slice(&body).unwrap()));
        if let Some((status, code)) = state.refused.get(&mac).copied() {
            // The real door ends the Instance's sessions on the Mac when the Hub refuses, and
            // keeps them when the Hub gives no answer.
            if status != 502 {
                state.sessions.retain(|_, on| *on != mac);
            }
            return door_error(status, code);
        }
        if let (Request::Inventory {}, true) =
            (&request, state.sessions.values().any(|m| *m == mac))
            && let Some((status, code)) = state.after_boot.take()
        {
            if status != 502 {
                state.sessions.retain(|_, on| *on != mac);
            }
            return door_error(status, code);
        }
        if state.close_fails && matches!(request, Request::Close { .. }) {
            return door_error(502, "devices.hub_unavailable");
        }
        state.hold.clone()
    };
    if let (Request::Session { .. }, Some(hold)) = (&request, hold) {
        hold.notified().await;
    }
    let mut state = door.0.lock().unwrap();
    let ended = json!({ "type": "error", "error": "session_not_found" });
    let holds = |state: &DoorState, id: &str| state.sessions.get(id) == Some(&mac);
    Json(match request {
        Request::Inventory {} => {
            json!({ "type": "inventory", "devices": state.devices.get(&mac).cloned().unwrap_or_default() })
        }
        Request::Session { device_id, .. } => {
            let devices = state.devices.get_mut(&mac).unwrap();
            let device = devices.iter_mut().find(|d| d["id"] == *device_id).unwrap();
            // A started emulator goes by its serial from then on.
            if device["platform"] == "android" && device["running"] == false {
                device["id"] = json!("emulator-5554");
            }
            device["running"] = json!(true);
            state.opened += 1;
            let id = format!("door-session-{}", state.opened);
            state.sessions.insert(id.clone(), mac.clone());
            json!({ "type": "session", "session_id": id, "width": 1206, "height": 2622 })
        }
        Request::Action { session_id, .. } if holds(&state, &session_id) => {
            json!({ "type": "done" })
        }
        Request::Screenshot { session_id } if holds(&state, &session_id) => {
            json!({ "type": "screenshot", "png": conn_support::base64::encode(&png()) })
        }
        Request::Close { session_id } if holds(&state, &session_id) => {
            state.sessions.remove(&session_id);
            json!({ "type": "done" })
        }
        _ => ended,
    })
    .into_response()
}

/// A 1206 x 2622 PNG without pixels.
fn png() -> Vec<u8> {
    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut header = 1206u32.to_be_bytes().to_vec();
    header.extend(2622u32.to_be_bytes());
    header.extend([8, 6, 0, 0, 0]);
    for (kind, data) in [(b"IHDR", header.as_slice()), (b"IEND", &[])] {
        png.extend(u32::try_from(data.len()).unwrap().to_be_bytes());
        png.extend(kind);
        png.extend(data);
        png.extend([0; 4]);
    }
    png
}

impl Door {
    fn state(&self) -> std::sync::MutexGuard<'_, DoorState> {
        self.0.lock().unwrap()
    }

    /// The operations that came since the last call.
    fn asked(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.state().asked)
    }

    fn refuse(&self, mac: &str, status: u16, code: &'static str) {
        self.state().refused.insert(mac.into(), (status, code));
    }

    fn allow(&self, mac: &str) {
        self.state().refused.remove(mac);
    }

    /// `mini` and `studio` have an iPhone with the same ID, `mini` also a stopped emulator, and
    /// `attic` is offline.
    async fn start() -> (Self, String) {
        let door = Self::default();
        {
            let mut state = door.state();
            let ready = json!({ "ios": "ready", "android": "ready" });
            state.macs = vec![
                ("mini".into(), ready),
                (
                    "studio".into(),
                    json!({ "ios": "ready", "android": "android_sdk_missing" }),
                ),
                (
                    "attic".into(),
                    json!({ "ios": "offline", "android": "offline" }),
                ),
            ];
            let phone =
                json!({ "id": "SAME", "name": "iPhone", "platform": "ios", "running": false });
            let pixel = json!({ "id": "Pixel_9", "name": "Pixel_9", "platform": "android", "running": false });
            state
                .devices
                .insert("mini".into(), vec![phone.clone(), pixel]);
            state.devices.insert("studio".into(), vec![phone]);
        }
        let app = Router::new()
            .route("/api/v1/devices/nodes", get(door_nodes))
            .route("/api/v1/devices/nodes/{node}", post(door_operation))
            .with_state(door.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (door, url)
    }
}

// ---------------------------------------------------------------- the server

#[derive(PartialEq)]
enum Reach {
    Macs,
    Nothing,
}

struct Server {
    dir: PathBuf,
    door: Door,
    origin: String,
    project: String,
    environment: Arc<Environment>,
    engine: Arc<SqliteEngine>,
    host: Arc<Host>,
    mcp: Arc<McpService>,
    servers: Arc<Mutex<Vec<conn_provider::McpServer>>>,
    /// The newest provider session's events, as its provider sends them.
    events: Arc<Mutex<Option<tokio::sync::mpsc::WeakSender<conn_provider::ProviderEvent>>>>,
    /// What live command output clients were sent.
    streamed: Arc<Mutex<String>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    async fn start() -> Self {
        Self::build(Reach::Macs, FakeProvider::new("claudeAgent")).await
    }

    async fn build(reach: Reach, fake: FakeProvider) -> Self {
        Self::build_on(reach, fake, None).await
    }

    /// A server on a home whose settings file is `settings`.
    async fn build_on(reach: Reach, fake: FakeProvider, settings: Option<Value>) -> Self {
        let (door, url) = Door::start().await;
        let dir = std::env::temp_dir().join(format!("conn-devices-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(settings) = settings {
            std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        }
        let environment =
            Arc::new(Environment::load(&dir, None, dir.clone(), Default::default()).unwrap());
        let host = Arc::new(Host::new(
            environment.clone(),
            None,
            VcsShared::default(),
            terminal::manager(Some(&environment)),
        ));
        let root = dir.to_string_lossy().into_owned();
        let project = SqliteEngine::project_id_for(&root);
        let (servers, events) = (fake.mcp_servers.clone(), fake.last_events.clone());
        let streamed = Arc::new(Mutex::new(String::new()));
        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: root,
        }];
        config.providers = vec![Arc::new(fake)];
        config.host = Some(host.clone());
        config.inherited_credentials = vec![CREDENTIAL.into()];
        let tapped = streamed.clone();
        config.command_output_tap = Some(Arc::new(move |_, chunk| {
            tapped.lock().unwrap().push_str(chunk)
        }));
        let engine = Arc::new(SqliteEngine::open(config).unwrap());
        let devices = (reach == Reach::Macs).then(|| {
            Devices::new(MacAccess {
                door: url,
                credential: CREDENTIAL.into(),
                program: env!("CARGO_BIN_EXE_conn-server").into(),
            })
        });
        let features = ServerFeatures {
            devices,
            ..ServerFeatures::default()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut deps = Deps {
            environment: Some(environment.clone()),
            engine: Some(engine.clone()),
            features: features.clone(),
            ..Deps::default()
        };
        let mcp = mcp::service(&deps, address).unwrap();
        deps.mcp = Some(mcp.clone());
        host.attach(EngineHooks {
            mcp: Some(mcp.clone()),
            features,
            ..EngineHooks::default()
        })
        .unwrap();
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: AuthStore::open(dir.join("auth.json")).unwrap(),
            descriptor: environment.subscribe_descriptor(),
            engine: Some(engine.clone()),
            deps,
        };
        let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            dir,
            door,
            origin: format!("http://{address}"),
            project,
            environment,
            engine,
            host,
            mcp,
            servers,
            events,
            streamed,
        }
    }

    /// A thread whose agent runs, as `message` tells the fake provider, with the credential the
    /// engine host gave it.
    async fn agent(&self, thread: &str, message: &str) -> Agent<'_> {
        self.servers.lock().unwrap().clear();
        self.engine
            .launch_thread(json!({
                "commandId": format!("launch-{thread}"), "threadId": thread,
                "projectId": self.project, "title": thread,
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"messageId": format!("m-{thread}"), "text": message, "attachments": []}
            }))
            .await
            .unwrap();
        let (bearer, credential) = until(|| self.granted()).await;
        let caller = self.mcp.resolve_thread_token(&bearer).unwrap();
        let wanted = if message == "hang" {
            "running"
        } else {
            "completed"
        };
        self.run_is(thread, 0, wanted).await;
        let mut agent = Agent::open(self, Caller::Thread(caller)).await;
        agent.credential = credential;
        agent
    }

    async fn run_is(&self, thread: &str, run: usize, wanted: &str) {
        for _ in 0..500 {
            let projection = self.engine.get_thread_projection(thread.into()).await;
            if projection.unwrap()["runs"][run]["status"] == wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("run {run} of {thread} never was {wanted}");
    }

    /// The `/mcp` bearer the newest provider session got, and the device credential a provider
    /// puts in its environment for it.
    fn granted(&self) -> Option<(String, Option<String>)> {
        let servers = self.servers.lock().unwrap();
        let (_, value) = servers.first()?.headers.first()?;
        let bearer = value.strip_prefix("Bearer ")?.to_owned();
        Some((bearer, conn_provider::session_device_credential(&servers)))
    }

    /// Everything the server wrote, for a search.
    fn written(&self) -> String {
        fn read(dir: &Path, out: &mut String) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                out.push_str(&format!("{}\n", path.display()));
                if path.is_dir() {
                    read(&path, out);
                } else if let Ok(bytes) = std::fs::read(&path) {
                    out.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
        }
        let mut out = String::new();
        read(&self.dir, &mut out);
        out
    }

    /// `POST /api/device-command` as a program other than the command would send it.
    async fn post(&self, credential: &str, body: Value) -> (u16, String) {
        let bearer = format!("Bearer {credential}");
        let answer = conn_devices::http::fetch(
            "POST",
            &format!("{}/api/device-command", self.origin),
            &[("authorization", &bearer)],
            Some(&body),
            Duration::from_secs(20),
            1024 * 1024,
        )
        .await
        .unwrap();
        (answer.status, String::from_utf8(answer.body).unwrap())
    }
}

async fn until<T>(mut ready: impl FnMut() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(value) = ready() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("it never became ready");
}

/// An agent's MCP client.
struct Agent<'a> {
    server: &'a Server,
    caller: Caller,
    session: String,
    /// `CONN_DEVICE_CREDENTIAL` in this agent's shells.
    credential: Option<String>,
}

impl<'a> Agent<'a> {
    async fn open(server: &'a Server, caller: Caller) -> Self {
        let mut agent = Self {
            server,
            caller,
            session: String::new(),
            credential: None,
        };
        let body = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test", "version": "0"}}});
        let reply = agent.send(&body).await;
        agent.session = reply
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("mcp-session-id"))
            .map(|(_, value)| value.clone())
            .unwrap();
        agent
    }

    async fn send(&self, body: &Value) -> conn_mcp::Reply {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.insert(
            "accept",
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if !self.session.is_empty() {
            headers.insert("mcp-session-id", self.session.parse().unwrap());
        }
        self.server
            .mcp
            .handle(
                self.caller.clone(),
                &Method::POST,
                &headers,
                body.to_string().as_bytes(),
            )
            .await
    }

    async fn request(&self, method: &str, params: Value) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let reply = self.send(&body).await;
        let text = reply.body.unwrap();
        for secret in [CREDENTIAL, LEAK, "door-session", "conn-device-"] {
            assert!(!text.contains(secret), "{secret} reached the agent: {text}");
        }
        serde_json::from_str(&text).unwrap()
    }

    async fn call(&self, tool: &str, args: Value) -> Value {
        let params = json!({"name": tool, "arguments": args});
        self.request("tools/call", params).await["result"].take()
    }

    async fn ok(&self, tool: &str, args: Value) -> Value {
        let result = self.call(tool, args).await;
        assert_eq!(result["isError"], false, "{tool}: {result}");
        let value = result["structuredContent"].clone();
        assert!(
            conn_mcp::tool_result_matches(tool, &value),
            "{tool}: {value}"
        );
        value
    }

    async fn error(&self, tool: &str, args: Value) -> String {
        let result = self.call(tool, args).await;
        assert_eq!(result["isError"], true, "{tool}: {result}");
        result["content"][0]["text"].as_str().unwrap().to_owned()
    }

    /// Opens a device and returns its command.
    async fn device(&self, host: &str, device: &str) -> String {
        let opened = self
            .ok("device_open", json!({"hostId": host, "deviceId": device}))
            .await;
        opened["agentDevice"]["command"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn tools(&self) -> Vec<String> {
        let listed = self.request("tools/list", json!({})).await;
        let tools = listed["result"]["tools"].as_array().unwrap().iter();
        tools
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .filter(|name| name.starts_with("device_"))
            .collect()
    }

    fn provider_session(&self) -> &str {
        let Caller::Thread(caller) = &self.caller else {
            panic!("not a thread");
        };
        &caller.provider_session_id
    }
}

/// Runs a command in a shell of `agent` that names `thread` as its own, and returns whether it
/// worked and what it printed.
async fn shell_as(
    command: &str,
    arguments: &str,
    agent: &Agent<'_>,
    thread: &str,
) -> (bool, String) {
    let mut shell = tokio::process::Command::new("sh");
    shell
        .args(["-c", &format!("{command} {arguments}")])
        .env("CONN_THREAD_ID", thread)
        .env_remove(conn_provider::DEVICE_CREDENTIAL_ENV);
    if let Some(credential) = &agent.credential {
        shell.env(conn_provider::DEVICE_CREDENTIAL_ENV, credential);
    }
    let output = shell.output().await.unwrap();
    let mut text = String::from_utf8(output.stdout).unwrap();
    text.push_str(&String::from_utf8(output.stderr).unwrap());
    for secret in [CREDENTIAL, LEAK, "door-session", "conn-device-"] {
        assert!(!text.contains(secret), "{secret} was printed: {text}");
    }
    (output.status.success(), text)
}

async fn shell(command: &str, arguments: &str, agent: &Agent<'_>) -> (bool, String) {
    let Caller::Thread(caller) = &agent.caller else {
        panic!("not a thread");
    };
    shell_as(command, arguments, agent, &caller.thread_id).await
}

fn command_id(command: &str) -> &str {
    command.rsplit(' ').next().unwrap()
}

// ---------------------------------------------------------------- session

#[tokio::test(flavor = "current_thread")]
async fn device_session_reaches_the_chosen_mac_for_every_operation() {
    let server = Server::start().await;
    let agent = server.agent("t1", "hang").await;

    let listed = agent.ok("device_list", json!({})).await;
    let hosts: Vec<&str> = listed["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|host| host["id"].as_str().unwrap())
        .collect();
    assert_eq!(hosts, ["node:mini", "node:studio", "node:attic"]);
    let status = &listed["hostStatuses"];
    assert_eq!(status["node:mini"], json!({"status": "ready"}));
    assert_eq!(
        status["node:attic"],
        json!({"status": "offline", "detail": "attic is offline. Try again when it is online."})
    );
    assert_eq!(
        listed["hosts"][1]["platforms"][1]["reason"],
        "The Android SDK is not installed on this Mac."
    );
    assert_eq!(listed["devices"].as_array().unwrap().len(), 3);
    let asked = server.door.asked();
    assert_eq!(
        asked.len(),
        2,
        "one operation for each ready Mac: {asked:?}"
    );

    // The same device ID on two Macs needs a Mac, by ID or by name.
    let ambiguous = agent
        .error("device_open", json!({"deviceId": "SAME"}))
        .await;
    assert!(
        ambiguous.contains("node:mini") && ambiguous.contains("Pass hostId"),
        "{ambiguous}"
    );
    server.door.asked();
    agent.device("node:studio", "SAME").await;
    let asked = server.door.asked();
    assert!(asked.iter().all(|(mac, _)| mac == "studio"), "{asked:?}");
    assert!(
        asked.contains(&(
            "studio".into(),
            json!({"op": "session", "device_id": "SAME", "start": true})
        )),
        "{asked:?}"
    );
    agent.device("mini", "SAME").await;
    server.door.asked();
    let open = agent.ok("device_list", json!({"hostId": "mini"})).await;
    assert_eq!(open["hosts"].as_array().unwrap().len(), 1);
    assert_eq!(open["open"].as_array().unwrap().len(), 2);

    let ambiguous = agent
        .error("device_screenshot", json!({"deviceId": "SAME"}))
        .await;
    assert!(ambiguous.contains("Pass hostId"), "{ambiguous}");
    server.door.asked();
    for (host, session) in [
        ("node:studio", "door-session-1"),
        ("mini", "door-session-2"),
    ] {
        let args = json!({"deviceId": "SAME", "hostId": host});
        let shot = agent.call("device_screenshot", args).await;
        assert_eq!(
            shot["structuredContent"]["screenshot"]["width"], 1206,
            "{shot}"
        );
        assert_eq!(shot["content"][1]["type"], "image");
        assert_eq!(shot["content"][1]["mimeType"], "image/png");
        let image = shot["content"][1]["data"].as_str().unwrap();
        assert_eq!(conn_support::base64::decode(image).unwrap(), png());
        let asked = server.door.asked();
        assert_eq!(asked.len(), 1, "each screenshot asks the door: {asked:?}");
        assert_eq!(
            asked[0].1,
            json!({"op": "screenshot", "session_id": session})
        );
    }

    let close = json!({"deviceId": "SAME", "hostId": "node:mini"});
    agent.ok("device_close", close.clone()).await;
    assert_eq!(
        server.door.asked(),
        [(
            "mini".to_owned(),
            json!({"op": "close", "session_id": "door-session-2"})
        )]
    );
    agent.ok("device_close", close).await;
    assert_eq!(server.door.asked(), [], "it was closed already");
    let error = agent
        .error("device_screenshot", json!({"hostId": "mini"}))
        .await;
    assert!(error.contains("No device is open"), "{error}");
    agent.ok("device_screenshot", json!({})).await;

    // A started emulator gets another ID, and the session follows it.
    agent.device("mini", "Pixel_9").await;
    agent
        .ok("device_screenshot", json!({"deviceId": "emulator-5554"}))
        .await;

    // An unavailable Mac says why, and is no unknown one.
    let offline = agent.error("device_open", json!({"hostId": "attic"})).await;
    assert!(offline.contains("attic is offline"), "{offline}");
    let unknown = agent.error("device_open", json!({"hostId": "local"})).await;
    assert!(unknown.starts_with("No device host local."), "{unknown}");

    // Nothing was installed and no credential was stored.
    let written = server.written();
    for absent in [
        CREDENTIAL,
        "daemonAuthToken",
        "/device/targets",
        "/device/hosts",
        "/tools/",
    ] {
        assert!(!written.contains(absent), "{absent} was written");
    }
    server.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn device_session_ends_when_the_hub_refuses_the_mac() {
    let server = Server::start().await;
    let agent = server.agent("t1", "hang").await;
    let command = agent.device("mini", "SAME").await;
    agent.device("studio", "SAME").await;

    // The user turns agents off on one Mac while both are open.
    server
        .door
        .refuse("mini", 403, "devices.agents_not_allowed");
    let denied = agent
        .error("device_screenshot", json!({"hostId": "mini"}))
        .await;
    assert!(
        denied.starts_with("Access denied: agents may not use devices on mini."),
        "{denied}"
    );
    // Discovery still named the Mac, and the operation after it was refused.
    let listed = agent.ok("device_list", json!({})).await;
    assert_eq!(
        listed["hostStatuses"]["node:mini"]["status"], "refused",
        "{listed}"
    );
    let denied = agent
        .error("device_open", json!({"hostId": "mini", "deviceId": "SAME"}))
        .await;
    assert!(denied.contains("Access denied"), "{denied}");
    agent
        .ok("device_screenshot", json!({"hostId": "studio"}))
        .await;

    // Permission that comes back does not bring back the session or its command.
    server.door.allow("mini");
    let error = agent
        .error("device_screenshot", json!({"hostId": "mini"}))
        .await;
    assert!(error.contains("No device is open"), "{error}");
    let (ran, text) = shell(&command, "tap 1 2", &agent).await;
    assert!(!ran && text.contains("has ended"), "{text}");

    // Offline is not refused.
    agent.device("mini", "SAME").await;
    server.door.refuse("mini", 409, "node.offline");
    let offline = agent
        .error("device_screenshot", json!({"hostId": "mini"}))
        .await;
    assert!(
        offline.contains("mini is offline") && !offline.contains("denied"),
        "{offline}"
    );

    // A door that cannot ask the Hub leaves the session for the next try.
    server.door.refuse("studio", 502, "devices.hub_unavailable");
    let error = agent
        .error("device_screenshot", json!({"hostId": "studio"}))
        .await;
    assert!(error.contains("Try again"), "{error}");
    let open = agent.ok("device_list", json!({})).await["open"].take();
    assert_eq!(open, json!([{"hostId": "node:studio", "deviceId": "SAME"}]));
    server.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn device_session_ends_with_its_thread() {
    let server = Server::start().await;
    let agent = server.agent("t1", "hang").await;
    let other = server.agent("t2", "hang").await;
    let command = agent.device("mini", "SAME").await;
    other.device("mini", "SAME").await;

    // A cleanup the door cannot carry out fails, so the engine tries it again.
    server.door.refuse("mini", 502, "devices.hub_unavailable");
    let close = || server.host.thread_closed("t1", ThreadClose::Archived);
    assert!(close().await.is_err());
    let (ran, text) = shell(&command, "tap 1 2", &agent).await;
    assert!(!ran && text.contains("has ended"), "{text}");
    server.door.allow("mini");
    server.door.asked();
    close().await.unwrap();
    assert_eq!(
        server.door.asked(),
        [(
            "mini".to_owned(),
            json!({"op": "close", "session_id": "door-session-1"})
        )]
    );
    other.ok("device_screenshot", json!({})).await;

    // A thread that ends while its device opens leaves no session behind.
    let hold = Arc::new(Notify::new());
    server.door.state().hold = Some(hold.clone());
    let ends = async {
        until(|| {
            let state = server.door.state();
            state
                .asked
                .iter()
                .any(|(_, op)| op["op"] == "session")
                .then_some(())
        })
        .await;
        close().await.unwrap();
        hold.notify_one();
    };
    server.door.asked();
    let args = json!({"hostId": "studio", "deviceId": "SAME"});
    let (error, ()) = tokio::join!(agent.error("device_open", args), ends);
    assert!(error.contains("closed while device_open"), "{error}");
    assert_eq!(
        server.door.state().sessions.len(),
        1,
        "only t2's session is open"
    );
    server.engine.shutdown().await;
}

/// Settling is the usual end of a thread: no archive or deletion follows.
#[tokio::test(flavor = "current_thread")]
async fn device_session_ends_when_its_thread_settles() {
    let server = Server::start().await;
    let agent = server.agent("t1", "hang").await;
    let other = server.agent("t2", "hang").await;
    agent.device("mini", "SAME").await;
    agent.device("studio", "SAME").await;
    other.device("mini", "SAME").await;
    server.door.asked();
    let dispatch = async |command: Value| {
        let command = conn_contract::from_json(command).unwrap();
        server.engine.dispatch(command).await.unwrap();
    };
    let run = json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"});
    dispatch(run).await;
    server.run_is("t1", 0, "interrupted").await;
    assert_eq!(server.door.asked(), [], "a stopped run keeps its devices");
    dispatch(json!({"type": "thread.settle", "commandId": "settle", "threadId": "t1"})).await;
    until(|| (server.door.state().sessions.len() == 1).then_some(())).await;
    let mut closed = server.door.asked();
    closed.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        closed,
        [
            (
                "mini".to_owned(),
                json!({"op": "close", "session_id": "door-session-1"})
            ),
            (
                "studio".to_owned(),
                json!({"op": "close", "session_id": "door-session-2"})
            ),
        ]
    );
    other.ok("device_screenshot", json!({})).await;
    server.engine.shutdown().await;
}

/// A started emulator has another ID. Unless that is known, no session or command is given.
#[tokio::test(flavor = "current_thread")]
async fn device_session_needs_the_started_emulators_id() {
    for (close_fails, status, code, says) in [
        (false, 502, "devices.hub_unavailable", "Try again"),
        (true, 502, "devices.hub_unavailable", "Try again"),
        (false, 403, "devices.agents_not_allowed", "Access denied"),
    ] {
        let server = Server::start().await;
        let agent = server.agent("t1", "hang").await;
        server.door.state().after_boot = Some((status, code));
        server.door.state().close_fails = close_fails;
        let stopped = json!({"hostId": "mini", "deviceId": "Pixel_9"});
        let error = agent.error("device_open", stopped).await;
        assert!(error.contains(says), "{error}");
        let left = server.door.state().sessions.len();
        assert_eq!(left, usize::from(close_fails), "{code}");
        // Whatever the door still holds, the thread has nothing open: not to list, not to see.
        server.door.allow("mini");
        let listed = agent.ok("device_list", json!({})).await;
        assert_eq!(listed["open"], json!([]), "{code}");
        for args in [json!({}), json!({"deviceId": "Pixel_9"})] {
            let error = agent.error("device_screenshot", args).await;
            assert!(
                error.contains("not open") || error.contains("No device is open"),
                "{error}"
            );
        }
        server.door.state().close_fails = false;

        // The next listing names it by serial. One command drives it, and closing it ends that.
        let command = agent.device("mini", "emulator-5554").await;
        assert!(shell(&command, "tap 1 2", &agent).await.0);
        agent
            .ok(
                "device_close",
                json!({"hostId": "mini", "deviceId": "emulator-5554"}),
            )
            .await;
        let (ran, text) = shell(&command, "tap 1 2", &agent).await;
        assert!(!ran && text.contains("has ended"), "{text}");
        let error = agent.error("device_screenshot", json!({})).await;
        assert!(error.contains("No device is open"), "{error}");
        // The failed open's place on the host is freed without another close.
        until(|| server.door.state().sessions.is_empty().then_some(())).await;
        server.engine.shutdown().await;
    }
}

// ---------------------------------------------------------------- command

#[tokio::test(flavor = "current_thread")]
async fn device_command_forwards_typed_actions_of_its_own_session_only() {
    let server = Server::start().await;
    let agent = server.agent("t1", "hang").await;
    let other = server.agent("t2", "hang").await;
    agent.device("studio", "SAME").await;
    let command = agent.device("mini", "SAME").await;
    let program = env!("CARGO_BIN_EXE_conn-server");
    assert_eq!(
        command,
        format!(
            "{program} device-command {} {}",
            server.origin,
            command_id(&command)
        ),
        "it names no Mac, device or credential"
    );
    server.door.asked();

    for (arguments, action) in [
        ("tap 10 20", json!({"type": "tap", "x": 10, "y": 20})),
        (
            "text 'a \"b\" $c'",
            json!({"type": "text", "text": "a \"b\" $c"}),
        ),
        ("button home", json!({"type": "button", "button": "home"})),
        (
            "launch com.example.app",
            json!({"type": "launch", "app_id": "com.example.app"}),
        ),
        (
            "swipe 1 2 3 4 50",
            json!({"type": "swipe", "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4, "duration_ms": 50}),
        ),
    ] {
        let (ran, text) = shell(&command, arguments, &agent).await;
        assert!(ran, "{arguments}: {text}");
        let sent = json!({"op": "action", "session_id": "door-session-2", "action": action});
        assert_eq!(server.door.asked(), [("mini".to_owned(), sent)]);
    }

    // No other target, operation or program.
    for arguments in [
        "tap 1 2 --udid OTHER",
        "--host node:studio tap 1 2",
        "shell id",
        "screenshot",
    ] {
        let (ran, text) = shell(&command, arguments, &agent).await;
        assert!(!ran && text.contains("Actions:"), "{arguments}: {text}");
    }
    let tap = json!({"type": "tap", "x": 1, "y": 2});
    let own = agent.credential.as_deref().unwrap();
    let id = command_id(&command);
    for body in [
        json!({"command": id, "action": tap, "hostId": "node:studio"}),
        json!({"command": id, "action": tap, "session_id": "door-session-1"}),
        json!({"command": id, "action": tap, "threadId": "t1"}),
        json!({"command": id, "action": {"type": "tap", "x": 1, "y": 2, "device_id": "x"}}),
        json!({"command": id, "action": {"type": "shell", "command": "id"}}),
        json!({"command": id, "op": "inventory"}),
        json!({"action": tap}),
    ] {
        assert_eq!(server.post(own, body.clone()).await.0, 400, "{body}");
    }
    let unknown = json!({"command": "no-such-command", "action": tap});
    assert_eq!(server.post(own, unknown).await.0, 410);
    let body = json!({"command": id, "action": tap});

    // The command's text is all another thread can read of it. With that, and the owner's thread
    // named as its own, another agent still answers as itself, also with a device of its own.
    other.device("mini", "SAME").await;
    server.door.asked();
    let (ran, text) = shell_as(&command, "tap 1 2", &other, "t1").await;
    assert!(!ran && text.contains("belongs to another thread"), "{text}");
    // A caller without devices, such as a delegated child, is refused with its own credential
    // and without one.
    let child = server.mcp.issue_thread_credential(ThreadCredentialRequest {
        thread_id: "t1".into(),
        provider_instance_id: "claudeAgent".into(),
        preview: false,
        device: false,
        subagent: true,
    });
    let bearer = child.authorization.strip_prefix("Bearer ").unwrap();
    let caller = server.mcp.resolve_thread_token(bearer).unwrap();
    let mut child = Agent::open(&server, Caller::Thread(caller)).await;
    let (ran, text) = shell(&command, "tap 1 2", &child).await;
    assert!(!ran && text.contains("no live agent session"), "{text}");
    child.credential = Some(conn_provider::device_credential(bearer));
    let (ran, text) = shell(&command, "tap 1 2", &child).await;
    assert!(!ran && text.contains("no device access"), "{text}");
    // Neither the command's ID nor the `/mcp` bearer is a credential here, and the device
    // credential is none for `/mcp`.
    for credential in [command_id(&command), bearer, CREDENTIAL] {
        assert_eq!(server.post(credential, body.clone()).await.0, 401);
    }
    assert!(server.mcp.resolve_thread_token(own).is_none());
    assert_eq!(
        server.door.asked(),
        [],
        "nothing refused here reached the door"
    );
    server.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn device_command_ends_with_its_session() {
    let server = Server::start().await;
    let agent = server.agent("t1", "hang").await;
    let ended = async |command: &str| {
        server.door.asked();
        let (ran, text) = shell(command, "tap 1 2", &agent).await;
        assert!(!ran && text.contains("has ended"), "{text}");
        assert_eq!(server.door.asked(), [], "an ended command asks nobody");
    };

    // Opening the device again replaces the session and its command.
    let first = agent.device("mini", "SAME").await;
    let second = agent.device("mini", "SAME").await;
    assert_eq!(
        server.door.state().sessions.len(),
        1,
        "the first session was closed"
    );
    ended(&first).await;
    assert!(shell(&second, "tap 1 2", &agent).await.0);

    agent.ok("device_close", json!({})).await;
    ended(&second).await;

    // A refusal reaches the shell without the door's text, and ends the command.
    let third = agent.device("mini", "SAME").await;
    server
        .door
        .refuse("mini", 403, "devices.agents_not_allowed");
    let (ran, text) = shell(&third, "tap 1 2", &agent).await;
    assert!(
        !ran && text.contains("Access denied: agents may not use devices on mini"),
        "{text}"
    );
    server.door.allow("mini");
    ended(&third).await;

    // A revoked credential runs nothing.
    let fourth = agent.device("mini", "SAME").await;
    server.host.session_closed(agent.provider_session());
    server.door.asked();
    let (ran, text) = shell(&fourth, "tap 1 2", &agent).await;
    assert!(!ran && text.contains("no live agent session"), "{text}");
    assert_eq!(server.door.asked(), []);
    let written = server.written();
    for command in [&first, &second, &third, &fourth] {
        assert!(
            !written.contains(command_id(command)),
            "a command was written"
        );
    }
    server.engine.shutdown().await;
}

/// An agent or a build prints its environment: the one an ACP agent's process gets, with the
/// `/mcp` bearer and the device credential, and the Instance credential under each name its host
/// gives it. None of them is in anything the server streams, stores or shows: not in output deltas,
/// wherever a chunk ends, nor in the completed command, its cold copy, or another thread's view.
#[tokio::test(flavor = "current_thread")]
async fn device_command_credentials_leave_no_trace_when_an_agent_prints_them() {
    let server = Server::start().await;
    let turns = conn_engine::TurnStore::open(&server.dir.join("turns-v3.sqlite")).unwrap();
    let hub = conn_engine::ThreadActorHub::new(Arc::new(turns));
    server.engine.attach_turn_hub(Arc::new(hub));
    let owner = server.agent("owner", "hang").await;
    let (bearer, device) = server.granted().unwrap();
    let mut env = vec![("HOME".to_owned(), "/home/agent".to_owned())];
    for name in ["ORBIT_MODEL_KEY", "ANTHROPIC_AUTH_TOKEN", "ROUTER_TOKEN"] {
        env.push((name.into(), CREDENTIAL.into()));
    }
    let granted = server.servers.lock().unwrap().clone();
    conn_provider_acp::apply_thread_environment(&mut env, "owner", &granted, "/bin/conn-server");
    env.push(("LANG".into(), "C".into()));
    let secrets = [bearer, device.unwrap(), CREDENTIAL.to_owned()];
    assert_eq!(owner.credential.as_ref(), Some(&secrets[1]));
    let events = server
        .events
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .upgrade()
        .unwrap();
    let send = async |event: conn_provider::ProviderEvent| events.send(event).await.unwrap();
    let projection = server
        .engine
        .get_thread_projection("owner".into())
        .await
        .unwrap();
    let run = projection["runs"][0]["id"].clone();
    let item = |id: &str, status: &str, output: Value| {
        let item = json!({
            "id": id, "threadId": "owner", "type": "command_execution", "runId": run,
            "ordinal": 5, "status": status, "title": null, "nodeId": null,
            "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null,
            "parentItemId": null, "startedAt": null, "completedAt": null,
            "updatedAt": "2026-12-26T00:00:00.000Z", "input": "env", "output": output,
        });
        conn_provider::ProviderEvent::TurnItemUpdated {
            turn_item: conn_contract::from_json(item).unwrap(),
        }
    };
    let dump: String = env
        .iter()
        .map(|(name, value)| format!("{name}={value}\n"))
        .collect();
    let mut clean = dump.clone();
    for secret in &secrets {
        assert!(dump.contains(secret.as_str()));
        clean = clean.replace(secret.as_str(), "[REDACTED]");
    }
    assert_eq!(clean.matches("[REDACTED]").count(), 5, "{clean}");
    send(item("dump", "running", Value::Null)).await;
    // Chunks this short split every credential, some of them more than once.
    for chunk in dump.as_bytes().chunks(13) {
        send(conn_provider::ProviderEvent::CommandOutputDelta {
            thread_id: "owner".into(),
            item_id: "dump".into(),
            chunk: String::from_utf8(chunk.to_vec()).unwrap(),
        })
        .await;
    }
    until(|| (*server.streamed.lock().unwrap() == clean).then_some(())).await;
    send(item("dump", "completed", json!(dump))).await;
    // Larger than what stays inline, so its whole text goes to the cold copy.
    let build = format!("{}{dump}", "compiling\n".repeat(40_000));
    send(item("build", "completed", json!(build))).await;

    let reader = server.agent("reader", "hang").await;
    let mut seen = Value::Null;
    for _ in 0..500 {
        let args = json!({"threadId": "owner", "view": "activity", "limit": 50});
        seen = reader.ok("conn_thread_read", args).await;
        if seen.to_string().contains("compiling") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let seen = seen.to_string();
    assert!(seen.contains("ORBIT_MODEL_KEY=[REDACTED]"), "{seen}");
    server.engine.shutdown().await;
    let written = server.written();
    assert!(written.contains("ORBIT_MODEL_KEY=[REDACTED]"));
    for text in [seen.as_str(), &written] {
        for secret in &secrets {
            // Its last characters, which no name or prefix has.
            let part = &secret[secret.len() - 16..];
            assert!(
                !text.contains(part),
                "a credential, or a part of one, was kept"
            );
        }
    }
}

/// A shared process (Codex's `app-server`) keeps a thread's credential through a worktree handoff
/// and gives it to the thread's next session. The command stays with the session that got it.
#[tokio::test(flavor = "current_thread")]
async fn device_command_ends_when_a_shared_runtime_replaces_its_session() {
    let fake = FakeProvider::new("claudeAgent").with_shared_runtime();
    let server = Server::build(Reach::Macs, fake).await;
    for args in [
        ["init", "-q", "-b", "main", "."].as_slice(),
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    ] {
        let mut git = std::process::Command::new("git");
        git.current_dir(&server.dir).args(args);
        conn_support::git_guard::scrub_inherited_env(&mut git);
        assert!(git.output().unwrap().status.success());
    }
    let agent = server.agent("t1", "hang").await;
    let command = agent.device("mini", "SAME").await;
    assert!(shell(&command, "tap 1 2", &agent).await.0);
    let before = server.granted();

    let moved = agent
        .ok(
            "conn_worktree_handoff",
            json!({"branch": "feature/devices", "startFromOrigin": false, "continuationPrompt": "hang"}),
        )
        .await;
    assert_eq!(moved["continuation"]["status"], "scheduled", "{moved}");
    server.run_is("t1", 1, "running").await;
    assert_eq!(
        server.granted(),
        before,
        "the next session holds the same credential"
    );
    server.door.asked();
    let (ran, text) = shell(&command, "tap 1 2", &agent).await;
    assert!(!ran && text.contains("has ended"), "{text}");
    assert_eq!(server.door.asked(), []);
    // The device session is the thread's, and the next session opens a command of its own.
    agent.ok("device_screenshot", json!({})).await;
    let next = agent.device("mini", "SAME").await;
    assert!(shell(&next, "tap 1 2", &agent).await.0);
    server.engine.shutdown().await;
}

// ---------------------------------------------------------------- callers

const CALLS: [&str; 4] = [
    "device_list",
    "device_open",
    "device_screenshot",
    "device_close",
];

fn arguments(tool: &str) -> Value {
    if tool == "device_list" {
        json!({"hostId": "node:mini"})
    } else {
        json!({"hostId": "node:mini", "deviceId": "SAME"})
    }
}

#[tokio::test(flavor = "current_thread")]
async fn device_callers_need_the_macs_permission_and_no_old_setting() {
    let server = Server::start().await;
    let agent = server.agent("t1", "hang").await;
    let mut tools = agent.tools().await;
    tools.sort();
    assert_eq!(
        tools,
        [
            "device_close",
            "device_list",
            "device_open",
            "device_screenshot"
        ]
    );
    for tool in CALLS {
        let result = agent.call(tool, arguments(tool)).await;
        assert_eq!(result["isError"], false, "{tool}: {result}");
    }

    // What an older client still sends grants nothing on a Mac that refuses, and is not kept.
    agent.device("mini", "SAME").await;
    let project = json!({ (server.project.clone()): {"enableAgentDeviceAccess": true} });
    let old = json!({
        "enableDeviceSupport": true, "enableAgentDeviceAccess": true,
        "projectSettingsOverrides": project
    });
    let kept = server.environment.settings.update(old, None).unwrap();
    assert!(!kept.to_string().contains("evice"), "{kept}");
    server
        .door
        .refuse("mini", 403, "devices.agents_not_allowed");
    let shot = agent
        .call("device_screenshot", arguments("device_screenshot"))
        .await;
    let message = shot["content"][0]["text"].as_str().unwrap();
    assert!(message.starts_with("Access denied"), "{message}");
    assert_eq!(
        shot["structuredContent"],
        json!({"error": {"_tag": "DeviceToolUnavailableError", "operation": "screenshot",
            "failureCount": 1, "message": message}})
    );
    let denied = agent.error("device_open", arguments("device_open")).await;
    assert!(denied.contains("Access denied"), "{denied}");
    server.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn device_callers_without_a_thread_capability_or_live_run_are_refused() {
    let server = Server::start().await;
    let agent = server.agent("t1", "hang").await;
    agent.device("mini", "SAME").await;
    server.door.asked();

    let outside = Agent::open(
        &server,
        Caller::Client(ClientCaller {
            session_id: "outside".into(),
            max_runtime_mode: Some("full-access"),
            ..ClientCaller::default()
        }),
    )
    .await;
    assert_eq!(outside.tools().await, Vec::<String>::new());
    for tool in CALLS {
        let params = json!({"name": tool, "arguments": arguments(tool)});
        let answer = outside.request("tools/call", params).await;
        assert_eq!(answer["error"]["code"], -32602, "{tool}: {answer}");
    }

    let credential = server.mcp.issue_thread_credential(ThreadCredentialRequest {
        thread_id: "t1".into(),
        provider_instance_id: "claudeAgent".into(),
        preview: false,
        device: false,
        subagent: false,
    });
    let token = credential.authorization.strip_prefix("Bearer ").unwrap();
    let caller = server.mcp.resolve_thread_token(token).unwrap();
    let without = Agent::open(&server, Caller::Thread(caller)).await;
    assert_eq!(without.tools().await, Vec::<String>::new());
    for tool in CALLS {
        let result = without.call(tool, arguments(tool)).await;
        assert_eq!(result["isError"], true, "{tool}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("This thread has no device access."),
            "{text}"
        );
        let tag = &result["structuredContent"]["error"]["_tag"];
        let expected = (tool == "device_screenshot").then_some("DeviceToolUnavailableError");
        assert_eq!(tag.as_str(), expected, "{tool}");
    }

    // A thread whose run is over reads and changes nothing.
    let idle = server.agent("t2", "hello").await;
    for tool in ["device_open", "device_close"] {
        let error = idle.error(tool, arguments(tool)).await;
        assert!(
            error.contains("no longer owns an active thread run"),
            "{tool}: {error}"
        );
    }
    assert_eq!(
        server.door.asked(),
        [],
        "no refused caller reached the door"
    );
    server.engine.shutdown().await;
}

/// A server that reaches no Mac offers no device tool.
#[tokio::test(flavor = "current_thread")]
async fn device_callers_get_no_tools_from_a_server_without_a_door() {
    let server = Server::build(Reach::Nothing, FakeProvider::new("claudeAgent")).await;
    let agent = server.agent("t1", "hang").await;
    assert!(matches!(&agent.caller, Caller::Thread(caller) if !caller.device));
    assert_eq!(agent.tools().await, Vec::<String>::new());
    server.engine.shutdown().await;
}

/// A home from the time Conn Server had its own device hosts: a thread uses the Macs through the
/// door alone, and nothing answers where the panel's streams were.
#[tokio::test(flavor = "current_thread")]
async fn device_cleanup_leaves_an_old_home_with_the_door_alone() {
    let old = json!({
        "enableDeviceSupport": false, "enableAgentDeviceAccess": false,
        "deviceHosts": [{"id": "mini", "label": "mini", "target": "192.0.2.10"}],
        "easDeviceHosts": [{"kind": "eas", "id": "h", "label": "H",
            "accessToken": "synthetic-cloud-token"}],
        "guestSharingEnabled": true
    });
    let fake = FakeProvider::new("claudeAgent");
    let server = Server::build_on(Reach::Macs, fake, Some(old)).await;
    assert_eq!(
        json!(server.environment.settings.raw()),
        json!({"guestSharingEnabled": true})
    );

    let agent = server.agent("t1", "hang").await;
    let command = agent.device("mini", "SAME").await;
    server.door.asked();
    let (worked, printed) = shell(&command, "tap 1 2", &agent).await;
    assert!(worked, "{printed}");
    agent.ok("device_close", arguments("device_close")).await;
    let operations: Vec<Value> = server
        .door
        .asked()
        .into_iter()
        .map(|(mac, body)| json!([mac, body["op"]]))
        .collect();
    assert_eq!(
        json!(operations),
        json!([["mini", "action"], ["mini", "close"]])
    );

    for (method, path) in [
        ("GET", "/api/device-hub/api/devices"),
        (
            "GET",
            "/api/device-hub/vendor/serve-sim/helper/SAME/stream.mjpeg?hostId=mini",
        ),
        (
            "POST",
            "/api/device-hub/vendor/serve-sim/api/screenshot?device=SAME",
        ),
    ] {
        let url = format!("{}{path}", server.origin);
        let wait = Duration::from_secs(20);
        let answer = conn_devices::http::fetch(method, &url, &[], None, wait, 1024).await;
        assert_eq!(answer.unwrap().status, 404, "{method} {path}");
    }
    let written = server.written();
    for gone in ["192.0.2.10", "synthetic-cloud-token"] {
        assert!(!written.contains(gone), "{gone} is still in the home");
    }
    server.engine.shutdown().await;
}
