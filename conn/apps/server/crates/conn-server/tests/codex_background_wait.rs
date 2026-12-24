//! `conn_background_wait` on Codex, through the real Codex provider, engine and `/mcp`
//! against a scripted app-server; no CLI or model runs. A background command the agent waits
//! on keeps the thread's work unsettled (`conn_thread_wait` with `untilDelegatedWorkSettled`)
//! until it exits and the wake run it starts ends. A command nobody waits on (a dev server)
//! holds nothing.
//!
//! Lives in `conn-server/tests/` so `conn-mcp` carries no dev-dependency on provider crates.

#![expect(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "integration test harness"
)]

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use conn_engine::{
    AgentSession, AgentTools, Engine, EngineConfig, IdleTimeout, ProjectConfig, SqliteEngine,
};
use conn_mcp::{Caller, ClientCaller, Features, McpConfig, McpService, ThreadCredentialRequest};
use conn_provider_codex::{CodexConfig, CodexProvider};
use serde_json::{Value, json};

/// Issues the thread credentials and counts the sessions the engine closed.
#[derive(Default)]
struct CredentialHost {
    mcp: OnceLock<Arc<McpService>>,
    closed: AtomicUsize,
}

fn request(session: &AgentSession) -> ThreadCredentialRequest {
    ThreadCredentialRequest {
        thread_id: session.thread_id.clone(),
        provider_instance_id: session.provider_instance_id.clone(),
        subagent: session.subagent,
        preview: false,
        device: false,
    }
}

impl conn_engine::EngineHost for CredentialHost {
    fn agent_tools(&self, session: AgentSession) -> Option<AgentTools> {
        let entry = self.mcp.get()?.issue_thread_credential(request(&session));
        Some(AgentTools {
            servers: vec![conn_provider::McpServer {
                desktop: conn_provider::DesktopAccess::Unavailable,
                device_tools: false,
                name: conn_mcp::SERVER_NAME.to_owned(),
                url: entry.url,
                headers: vec![("Authorization".to_owned(), entry.authorization)],
            }],
            key: entry.provider_session_id,
        })
    }

    fn agent_tools_fit(&self, session: &AgentSession, key: &str) -> bool {
        self.mcp
            .get()
            .is_some_and(|mcp| mcp.thread_credential_fits(key, &request(session)))
    }

    fn session_closed(&self, key: &str) {
        self.closed.fetch_add(1, Ordering::SeqCst);
        if let Some(mcp) = self.mcp.get() {
            mcp.revoke_provider_session(key);
        }
    }
}

/// An app-server whose `bg` turn starts command `sleep 90` (process `4242`) and stays open
/// until `<script>.turn` exists; the command then runs until `<script>.command` exists. A wake
/// turn (`Background command completed…`) stays open until `<script>.wake` exists. Other turns
/// complete at once. Every line read goes to `<script>.stdin`. A wait gives up after 30 s.
const APP_SERVER: &str = r#"#!/bin/sh
emit() { printf '%s\n' "$1"; }
field() { printf '%s' "$line" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
wait_for() { i=0; while [ ! -f "$1" ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; }
n=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.stdin"
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) emit "{\"id\":$id,\"result\":{\"userAgent\":\"t3code_desktop/0.167.0 (x)\"}}" ;;
    *'"method":"model/list"'*) emit "{\"id\":$id,\"result\":{\"data\":[],\"nextCursor\":null}}" ;;
    *'"method":"mcpServerStatus/list"'*) emit "{\"id\":$id,\"result\":{\"data\":[]}}" ;;
    *'"method":"config/read"'*) emit "{\"id\":$id,\"result\":{\"config\":{}}}" ;;
    *'"method":"thread/start"'*)
      n=$((n+1))
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th$n\",\"createdAt\":1,\"updatedAt\":2}}}" ;;
    *'"method":"thread/resume"'*)
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"$(field threadId)\"}}}" ;;
    *'"method":"thread/backgroundTerminals/list"'*)
      emit "{\"id\":$id,\"result\":{\"data\":[{\"processId\":\"4242\"}],\"nextCursor\":null}}" ;;
    *'"method":"turn/start"'*'"text":"bg"'*)
      th=$(field threadId)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"tu$id\",\"startedAt\":null}}}"
      emit "{\"method\":\"item/started\",\"params\":{\"threadId\":\"$th\",\"turnId\":\"tu$id\",\"item\":{\"type\":\"commandExecution\",\"id\":\"cmd$id\",\"command\":\"sleep 90\",\"processId\":\"4242\",\"status\":\"inProgress\"}}}"
      (
        wait_for "$0.turn"
        emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"tu$id\",\"status\":\"completed\",\"completedAt\":3}}}"
        wait_for "$0.command"
        emit "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"$th\",\"turnId\":\"tu$id\",\"item\":{\"type\":\"commandExecution\",\"id\":\"cmd$id\",\"command\":\"sleep 90\",\"processId\":\"4242\",\"status\":\"completed\",\"exitCode\":0,\"aggregatedOutput\":\"\"}}}"
      ) & ;;
    *'"method":"turn/start"'*'Background command completed'*)
      th=$(field threadId)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"tu$id\",\"startedAt\":null}}}"
      (
        wait_for "$0.wake"
        emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"tu$id\",\"status\":\"completed\",\"completedAt\":4}}}"
      ) & ;;
    *'"method":"turn/start"'*)
      th=$(field threadId)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"tu$id\",\"startedAt\":null}}}"
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"tu$id\",\"status\":\"completed\",\"completedAt\":3}}}" ;;
    *'"method":"turn/interrupt"'*)
      emit "{\"id\":$id,\"result\":{}}"
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$(field threadId)\",\"turn\":{\"id\":\"$(field turnId)\",\"status\":\"interrupted\",\"completedAt\":3}}}" ;;
    '{"id":'*'"method":'*) emit "{\"id\":$id,\"result\":{}}" ;;
  esac
done
"#;

/// The thread credentials Codex got with each `thread/start`.
fn tokens(log: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines()
        .filter(|line| line.contains("\"method\":\"thread/start\""))
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            let config = &value["params"]["config"];
            let auth = config["mcp_servers.conn"]["http_headers"]["Authorization"].as_str()?;
            Some(auth.strip_prefix("Bearer ")?.to_owned())
        })
        .collect()
}

struct Client<'a> {
    service: &'a Arc<McpService>,
    caller: Caller,
    session: Option<String>,
    next_id: u64,
}

impl<'a> Client<'a> {
    async fn open(service: &'a Arc<McpService>, caller: Caller) -> Self {
        let mut client = Self {
            service,
            caller,
            session: None,
            next_id: 1,
        };
        let reply = client
            .raw(
                json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}}}),
            )
            .await;
        assert_eq!(reply.0, StatusCode::OK);
        client.session = Some(reply.2.unwrap());
        client
    }

    async fn raw(&self, body: Value) -> (StatusCode, Option<Value>, Option<String>) {
        let mut map = HeaderMap::new();
        map.insert("content-type", HeaderValue::from_static("application/json"));
        map.insert(
            "accept",
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Some(session) = &self.session {
            map.insert("mcp-session-id", HeaderValue::from_str(session).unwrap());
        }
        let reply = self
            .service
            .handle(
                self.caller.clone(),
                &Method::POST,
                &map,
                body.to_string().as_bytes(),
            )
            .await;
        let session = reply
            .headers
            .iter()
            .find(|(n, _)| *n == "mcp-session-id")
            .map(|(_, v)| v.clone());
        (
            reply.status,
            reply.body.map(|b| serde_json::from_str(&b).unwrap()),
            session,
        )
    }

    async fn ok(&mut self, tool: &str, args: Value) -> Value {
        self.next_id += 1;
        let (status, body, _) = self
            .raw(json!({
                "jsonrpc": "2.0",
                "id": self.next_id,
                "method": "tools/call",
                "params": {"name": tool, "arguments": args},
            }))
            .await;
        assert_eq!(status, StatusCode::OK);
        let reply = body.unwrap();
        let result = &reply["result"];
        assert_eq!(result["isError"], false, "{tool}: {reply}");
        result["structuredContent"].clone()
    }
}

struct DirGuard(PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The real engine and `/mcp` with the Codex provider on [`APP_SERVER`].
struct Fixture {
    dir: PathBuf,
    engine: Arc<SqliteEngine>,
    host: Arc<CredentialHost>,
    service: Arc<McpService>,
    project_id: String,
    _cleanup: DirGuard,
}

impl Fixture {
    fn new() -> Self {
        Self::with_idle(IdleTimeout::ProviderDefault)
    }

    /// With the idle session limit `idle`: the engine's reaper runs every half of it.
    fn with_idle(idle: IdleTimeout) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "conn-codex-bg-wait-{}",
            conn_support::hex::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let cleanup = DirGuard(dir.clone());
        let script = dir.join("codex");
        conn_support::test_util::executable(&script, APP_SERVER).unwrap();
        let codex = CodexProvider::new(
            "codex".into(),
            CodexConfig {
                binary: script,
                home_path: Some(dir.clone()),
                status_probe: false,
                model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
                ..CodexConfig::default()
            },
        );
        let host = Arc::new(CredentialHost::default());
        let root = dir.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.to_string_lossy().into_owned();
        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: root.clone(),
        }];
        config.providers = vec![Arc::new(codex)];
        config.host = Some(host.clone());
        config.idle_session = idle;
        let engine = Arc::new(SqliteEngine::open(config).unwrap());
        let service = McpService::new(McpConfig {
            listen_address: "0.0.0.0:4711".parse().unwrap(),
            refresh_provider: None,
            files: None,
            worktrees: None,
            peers: None,
            settings: None,
            pull_requests: None,
            clone_repository: None,
            thread_filings: None,
            features: Features::default(),
            engine: engine.clone(),
            environment_id: "env-test".into(),
            label: "Test".into(),
            server_version: "0.0.0".into(),
            platform: json!({"os": "linux", "arch": "x64"}),
            providers: Arc::new(|| {
                vec![json!({
                    "instanceId": "codex", "driver": "codex", "displayName": "Codex",
                    "enabled": true, "installed": true, "status": "ready",
                    "models": [{"slug": "gpt-6-luna", "name": "GPT-6 Luna"}],
                })]
            }),
        });
        host.mcp.set(service.clone()).ok().unwrap();
        Self {
            dir,
            engine,
            host,
            service,
            project_id: SqliteEngine::project_id_for(&root),
            _cleanup: cleanup,
        }
    }

    fn operator(&self) -> Caller {
        Caller::Client(ClientCaller {
            session_id: "swamp".into(),
            max_runtime_mode: Some("full-access"),
            ..ClientCaller::default()
        })
    }

    /// How many sessions the engine closed.
    fn closed_sessions(&self) -> usize {
        self.host.closed.load(Ordering::SeqCst)
    }

    /// Lets the scripted app-server go on: `turn`, `command` or `wake`.
    fn release(&self, what: &str) {
        std::fs::write(self.dir.join(format!("codex.{what}")), b"").unwrap();
    }

    async fn projection(&self, thread: &str) -> Value {
        self.engine
            .get_thread_projection(thread.into())
            .await
            .unwrap()
    }

    /// Polls the thread's projection until `done` holds.
    async fn until(&self, thread: &str, what: &str, done: impl Fn(&Value) -> bool) {
        let found = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if done(&self.projection(thread).await) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(found.is_ok(), "timed out waiting for {what}");
    }
}

/// Whether the projection shows the background command running.
fn command_running(projection: &Value) -> bool {
    projection["turnItems"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["type"] == "command_execution" && item["status"] == "running")
    })
}

async fn launch(c: &mut Client<'_>, f: &Fixture, message: &str) -> String {
    c.ok(
        "conn_thread_launch",
        json!({
            "projectId": f.project_id, "title": message, "message": message,
            "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
            "runtimeMode": "auto", "clientRequestId": message,
        }),
    )
    .await["threadId"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn settled(c: &mut Client<'_>, thread: &str, timeout_ms: u64) -> Value {
    c.ok(
        "conn_thread_wait",
        json!({"threadId": thread, "untilDelegatedWorkSettled": true, "timeoutMs": timeout_ms}),
    )
    .await
}

/// The agent waits on its background command: the thread's work stays unsettled after the
/// turn, after the command exits while the wake run runs, and settles with the wake run.
#[tokio::test(flavor = "current_thread")]
async fn codex_awaited_background_command_holds_until_wake_run_ends() {
    let f = Fixture::new();
    let mut c = Client::open(&f.service, f.operator()).await;
    let thread = launch(&mut c, &f, "bg").await;
    f.until(&thread, "the background command", command_running)
        .await;
    let token = tokens(&f.dir.join("codex.stdin")).pop().unwrap();
    let caller = f.service.resolve_thread_token(&token).unwrap();
    let mut agent = Client::open(&f.service, Caller::Thread(caller)).await;
    let marked = agent
        .ok(
            "conn_background_wait",
            json!({"taskIds": ["4242", "not-running"]}),
        )
        .await;
    assert_eq!(
        marked,
        json!({"matched": ["4242"], "unmatched": ["not-running"]})
    );

    f.release("turn");
    let first = c
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(first["status"], "completed", "{first}");
    let first_run = first["runId"].clone();
    let held = settled(&mut c, &thread, 300).await;
    assert_eq!(held["timedOut"], true, "the command still runs: {held}");
    assert!(held["resultRun"].is_null(), "{held}");
    let projection = f.projection(&thread).await;
    let tasks: Vec<&Value> = projection["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| {
            row["pendingBackgroundTasks"]
                .as_array()
                .into_iter()
                .flatten()
        })
        .collect();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0]["taskId"], "4242");
    assert_eq!(tasks[0]["kind"], "command");
    assert_eq!(tasks[0]["awaited"], true);

    // The command exits: its wake run starts before the roster lets go of it.
    f.release("command");
    f.until(&thread, "the wake run", |p| {
        p["runs"].as_array().is_some_and(|runs| runs.len() == 2)
    })
    .await;
    f.until(&thread, "the ended command to leave the roster", |p| {
        p["providerThreads"].as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                row["pendingBackgroundTasks"]
                    .as_array()
                    .is_none_or(Vec::is_empty)
            })
        })
    })
    .await;
    let waking = settled(&mut c, &thread, 300).await;
    assert_eq!(waking["timedOut"], true, "the wake run runs: {waking}");
    let projection = f.projection(&thread).await;

    f.release("wake");
    let done = settled(&mut c, &thread, 10_000).await;
    assert_eq!(done["timedOut"], false, "{done}");
    assert_eq!(done["resultRun"]["status"], "completed", "{done}");
    assert_ne!(done["resultRun"]["runId"], first_run, "{done}");
    let wake_run = projection["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["ordinal"] == 2)
        .unwrap()["id"]
        .clone();
    assert_eq!(done["resultRun"]["runId"], wake_run, "{done}");
    let wake = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["runId"] == wake_run && m["role"] == "user")
        .unwrap();
    assert!(
        wake["text"]
            .as_str()
            .unwrap()
            .starts_with("Background command completed (exit 0): sleep 90"),
        "{wake}"
    );
    f.engine.shutdown().await;
}

/// A background command nobody waits on (a dev server) holds nothing: the thread's work
/// settles with the turn while the command still runs.
#[tokio::test(flavor = "current_thread")]
async fn codex_unawaited_background_command_does_not_hold_settled_work() {
    let f = Fixture::new();
    let mut c = Client::open(&f.service, f.operator()).await;
    let thread = launch(&mut c, &f, "bg").await;
    f.until(&thread, "the background command", command_running)
        .await;
    f.release("turn");
    let done = settled(&mut c, &thread, 10_000).await;
    assert_eq!(done["timedOut"], false, "{done}");
    assert_eq!(done["resultRun"]["status"], "completed", "{done}");
    assert!(command_running(&f.projection(&thread).await));
    f.release("command");
    f.release("wake");
    f.engine.shutdown().await;
}

/// A plain Codex run with no background work settles with its turn.
#[tokio::test(flavor = "current_thread")]
async fn codex_run_without_background_work_settles() {
    let f = Fixture::new();
    let mut c = Client::open(&f.service, f.operator()).await;
    let thread = launch(&mut c, &f, "hello").await;
    let done = settled(&mut c, &thread, 10_000).await;
    assert_eq!(done["timedOut"], false, "{done}");
    assert_eq!(done["resultRun"]["status"], "completed", "{done}");
    assert_eq!(done["resultRun"]["runId"], done["runId"], "{done}");
    f.engine.shutdown().await;
}

/// The idle limit for the reaper tests; the reaper looks every half of it.
const SHORT_IDLE: Duration = Duration::from_millis(300);

/// The awaited command is quiet for several idle limits: the engine keeps the idle session
/// open (its pending background work pins it), so the thread stays unsettled, and the
/// command's end still wakes the agent.
#[tokio::test(flavor = "current_thread")]
async fn an_idle_codex_session_with_an_awaited_command_is_not_reaped() {
    let f = Fixture::with_idle(IdleTimeout::After(SHORT_IDLE));
    let mut c = Client::open(&f.service, f.operator()).await;
    let thread = launch(&mut c, &f, "bg").await;
    f.until(&thread, "the background command", command_running)
        .await;
    let token = tokens(&f.dir.join("codex.stdin")).pop().unwrap();
    let caller = f.service.resolve_thread_token(&token).unwrap();
    let mut agent = Client::open(&f.service, Caller::Thread(caller)).await;
    agent
        .ok("conn_background_wait", json!({"taskIds": ["4242"]}))
        .await;
    f.release("turn");
    let first = c
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(first["status"], "completed", "{first}");

    tokio::time::sleep(SHORT_IDLE * 5).await;
    assert_eq!(f.closed_sessions(), 0, "the idle session was reaped");
    let held = settled(&mut c, &thread, 300).await;
    assert_eq!(held["timedOut"], true, "the command still runs: {held}");
    let projection = f.projection(&thread).await;
    let awaited = projection["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| {
            row["pendingBackgroundTasks"]
                .as_array()
                .into_iter()
                .flatten()
        })
        .any(|task| task["taskId"] == "4242" && task["awaited"] == true);
    assert!(awaited, "{}", projection["providerThreads"]);

    f.release("command");
    f.release("wake");
    let done = settled(&mut c, &thread, 10_000).await;
    assert_eq!(done["timedOut"], false, "{done}");
    assert_ne!(done["resultRun"]["runId"], first["runId"], "{done}");
    f.engine.shutdown().await;
}

/// Control: with only an unawaited command running, the idle session is reaped as before.
#[tokio::test(flavor = "current_thread")]
async fn an_idle_codex_session_with_only_an_unawaited_command_is_reaped() {
    let f = Fixture::with_idle(IdleTimeout::After(SHORT_IDLE));
    let mut c = Client::open(&f.service, f.operator()).await;
    let thread = launch(&mut c, &f, "bg").await;
    f.until(&thread, "the background command", command_running)
        .await;
    f.release("turn");
    c.ok(
        "conn_thread_wait",
        json!({"threadId": thread, "timeoutMs": 10_000}),
    )
    .await;
    let reaped = tokio::time::timeout(Duration::from_secs(10), async {
        while f.closed_sessions() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(reaped.is_ok(), "the idle session was not reaped");
    f.release("command");
    f.release("wake");
    f.engine.shutdown().await;
}
