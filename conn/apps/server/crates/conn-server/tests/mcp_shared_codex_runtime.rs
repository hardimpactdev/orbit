//! A worktree handoff on Codex's shared `app-server`: the process outlives the caller's
//! session, so its MCP credential stays valid and the continuation reuses it, as upstream's
//! `ProviderSessionManager` keeps and reuses a credential across a shared-session handoff.
//! The real Codex provider runs against a scripted app-server; no CLI or model runs.
//!
//! Lives in `conn-server/tests/` rather than `conn-mcp` so `conn-mcp` carries no dev-dependency
//! on concrete provider crates.

#![expect(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "integration test harness"
)]

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
    time::Duration,
};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use conn_contract::from_json;
use conn_engine::{AgentSession, AgentTools, Engine, EngineConfig, ProjectConfig, SqliteEngine};
use conn_mcp::{
    Caller, ClientCaller, Features, McpConfig, McpService, ThreadCredentialRequest, WorktreeConfig,
};
use conn_provider_codex::{CodexConfig, CodexProvider};
use serde_json::{Value, json};

#[derive(Default)]
struct CredentialHost(OnceLock<Arc<McpService>>);

fn request(session: &AgentSession) -> ThreadCredentialRequest {
    ThreadCredentialRequest {
        thread_id: session.thread_id.clone(),
        provider_instance_id: session.provider_instance_id.clone(),
        subagent: session.subagent,
        preview: true,
        device: !session.subagent,
    }
}

impl conn_engine::EngineHost for CredentialHost {
    fn agent_tools(&self, session: AgentSession) -> Option<AgentTools> {
        let entry = self.0.get()?.issue_thread_credential(request(&session));
        Some(AgentTools {
            servers: vec![conn_provider::McpServer {
                desktop: if session.subagent {
                    conn_provider::DesktopAccess::Unavailable
                } else {
                    conn_provider::DesktopAccess::WithBrowser
                },
                device_tools: !session.subagent,
                name: conn_mcp::SERVER_NAME.to_owned(),
                url: entry.url,
                headers: vec![("Authorization".to_owned(), entry.authorization)],
            }],
            key: entry.provider_session_id,
        })
    }

    fn agent_tools_fit(&self, session: &AgentSession, key: &str) -> bool {
        self.0
            .get()
            .is_some_and(|mcp| mcp.thread_credential_fits(key, &request(session)))
    }

    fn session_closed(&self, key: &str) {
        if let Some(mcp) = self.0.get() {
            mcp.revoke_provider_session(key);
        }
    }
}

/// An app-server that numbers its threads, keeps `hang` turns open, completes other turns at
/// once, and logs every line it reads to `<script>.stdin`.
const APP_SERVER: &str = r#"#!/bin/sh
n=0
emit() { printf '%s\n' "$1"; }
field() { printf '%s' "$line" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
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
    *'"method":"turn/start"'*'"text":"hang"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"hang$id\",\"startedAt\":null}}}" ;;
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

fn tokens(log: &Path, method: &str) -> Vec<String> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines()
        .filter(|line| line.contains(&format!("\"method\":\"{method}\"")))
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            let config = &value["params"]["config"];
            let auth = config["mcp_servers.conn"]["http_headers"]["Authorization"].as_str()?;
            Some(auth.strip_prefix("Bearer ")?.to_owned())
        })
        .collect()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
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
        let value = result["structuredContent"].clone();
        assert_eq!(
            serde_json::from_str::<Value>(result["content"][0]["text"].as_str().unwrap()).unwrap(),
            value
        );
        value
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    conn_support::git_guard::scrub_inherited_env(&mut cmd);
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct DirGuard(PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_handoff_on_a_shared_codex_process_keeps_and_reuses_the_credential() {
    let dir = std::env::temp_dir().join(format!(
        "conn-codex-app-server-{}",
        conn_support::hex::random_hex(6)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let _cleanup = DirGuard(dir.clone());

    let script = dir.join("codex");
    conn_support::test_util::executable(&script, APP_SERVER).unwrap();
    let log = dir.join("codex.stdin");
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

    let state_dir = dir.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let repo = dir.join("repo");
    let repo_init = repo.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&repo_init).unwrap();
        run_git(&repo_init, &["init", "-q", "-b", "main"]);
        run_git(
            &repo_init,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
    })
    .await
    .unwrap();

    let files = Arc::new(conn_files::Files::open(&state_dir).unwrap());
    let repo_root = repo.to_string_lossy().into_owned();
    let mut config = EngineConfig::new(state_dir.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: repo_root.clone(),
    }];
    config.providers = vec![Arc::new(codex)];
    config.host = Some(host.clone());
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let project_id = SqliteEngine::project_id_for(&repo_root);

    let worktrees_dir = state_dir.join("worktrees");
    let service = McpService::new(McpConfig {
        listen_address: "0.0.0.0:4711".parse().unwrap(),
        refresh_provider: None,
        files: Some(files),
        worktrees: Some(WorktreeConfig {
            directory: Arc::new(move || worktrees_dir.clone()),
            settings: Arc::new(|| json!({})),
            terminals: None,
            hub: conn_vcs::VcsHub::default(),
        }),
        peers: None,
        settings: None,
        pull_requests: None,
        clone_repository: None,
        thread_filings: None,
        features: Features {
            preview: Some(conn_preview::tabs::Preview::new(state_dir.clone())),
            tool_results: Some(conn_provider::McpToolResults::default()),
            ..Features::default()
        },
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
    host.0.set(service.clone()).ok().unwrap();

    let agent = |token: &str| service.resolve_thread_token(token).map(Caller::Thread);
    let client_caller = Caller::Client(ClientCaller {
        session_id: "swamp".into(),
        max_runtime_mode: Some("full-access"),
        ..ClientCaller::default()
    });
    let mut c = Client::open(&service, client_caller).await;
    let mut launch = async |title: &str| {
        c.ok(
            "conn_thread_launch",
            json!({
                "projectId": project_id, "title": title, "message": "hang",
                "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
                "runtimeMode": "auto", "clientRequestId": title,
            }),
        )
        .await["threadId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let one = launch("One").await;
    until("the first thread to start", || {
        tokens(&log, "thread/start").len() == 1
    })
    .await;
    launch("Two").await;
    until("the second thread to start on the same app-server", || {
        tokens(&log, "thread/start").len() == 2
    })
    .await;
    let started = tokens(&log, "thread/start");
    let (first, second) = (started[0].clone(), started[1].clone());
    assert_ne!(first, second);

    let caller = agent(&first).expect("the first thread's credential works");
    let mut moving = Client::open(&service, caller).await;
    let moved = moving
        .ok(
            "conn_worktree_handoff",
            json!({"branch": "feature/shared", "startFromOrigin": false, "continuationPrompt": "go on"}),
        )
        .await;
    assert_eq!(moved["continuation"]["status"], "scheduled");
    let ended = c
        .ok(
            "conn_thread_wait",
            json!({"threadId": one, "timeoutMs": 10000}),
        )
        .await;
    assert_eq!(
        ended["status"], "completed",
        "the continuation ran: {ended}"
    );
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(
        text.contains("\"method\":\"thread/unsubscribe\""),
        "the old session left the shared process: {text}"
    );
    assert_eq!(
        text.matches("\"method\":\"initialize\"").count(),
        1,
        "one app-server"
    );

    // The continuation's session reuses the credential the live process holds.
    let resumed = tokens(&log, "thread/resume");
    assert_eq!(resumed, std::slice::from_ref(&first), "{text}");
    let caller = agent(&first).expect("the credential survives the handoff");
    let mut continuation = Client::open(&service, caller).await;
    let status = continuation.ok("conn_worktree_status", json!({})).await;
    assert_eq!(status["worktreePath"], moved["worktreePath"]);
    assert_eq!(status["branch"], "feature/shared");
    assert!(agent(&second).is_some(), "the other thread keeps its own");

    // Deleting the thread closes its session; the shared process still runs, yet upstream revokes
    // a deleted thread's credentials (`revokeMcpCredential`).
    engine
        .dispatch(
            from_json(json!({"type": "thread.delete", "commandId": "delete-one", "threadId": one}))
                .unwrap(),
        )
        .await
        .unwrap();
    until("the deleted thread's credential to go", || {
        agent(&first).is_none()
    })
    .await;
    assert!(agent(&second).is_some());
    engine.shutdown().await;
}

#[derive(Clone, Copy)]
enum Role {
    Main,
    LinkedMain,
    LocalChild,
    LinkedChild,
}

/// Whether the server reaches Macs for its agents' device tools.
#[derive(Clone, Copy, PartialEq)]
enum Macs {
    Reached,
    None,
}

struct Settings(Arc<conn_server::environment::Environment>);

impl conn_devices::SettingsAccess for Settings {
    fn read(&self) -> serde_json::Map<String, Value> {
        self.0.settings.raw()
    }
    fn update(&self, _: Value) -> conn_devices::BoxFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.0.settings.subscribe()
    }
}

/// Drive the real engine, Host and provider through credential issuance to the stub's
/// turn/start. A link alone is not a delegation.
async fn codex_context(role: Role, mut settings: Value, macs: Macs) -> Value {
    use conn_server::{
        environment::Environment,
        host::{EngineHooks, Host},
        methods::{Deps, terminal, vcs::VcsShared},
        routes::mcp,
    };

    let dir = std::env::temp_dir().join(format!("conn-context-{}", conn_support::uuid_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let _cleanup = DirGuard(dir.clone());
    let script = dir.join("codex");
    conn_support::test_util::executable(&script, APP_SERVER).unwrap();
    let log = dir.join("codex.stdin");
    let environment =
        Arc::new(Environment::load(&dir, None, dir.clone(), Default::default()).unwrap());
    let root = dir.to_string_lossy().into_owned();
    let project = SqliteEngine::project_id_for(&root);
    if let Some(overrides) = settings.as_object_mut().unwrap().remove("project") {
        settings["projectSettingsOverrides"] = json!({ (project.clone()): overrides });
    }
    environment.settings.update(settings, None).unwrap();
    let host = Arc::new(Host::new(
        environment.clone(),
        None,
        VcsShared::default(),
        terminal::manager(Some(&environment)),
    ));
    let mut config = EngineConfig::new(dir.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: root,
    }];
    config.providers = vec![Arc::new(CodexProvider::new(
        "codex".into(),
        CodexConfig {
            binary: script,
            home_path: Some(dir.clone()),
            status_probe: false,
            model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
            ..CodexConfig::default()
        },
    ))];
    config.host = Some(host.clone());
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let devices = conn_devices::Devices::start(conn_devices::Config {
        state_dir: dir.clone(),
        base_dir: dir.clone(),
        cwd: dir.clone(),
        environment_id: environment.environment_id().to_owned(),
        settings: Arc::new(Settings(environment.clone())),
        macs: (macs == Macs::Reached).then(|| conn_devices::MacAccess {
            door: "http://127.0.0.1:9".into(),
            credential: "synthetic".into(),
            program: "conn-server".into(),
        }),
    });
    let features = conn_server::feature_ports::ServerFeatures {
        devices: Some(devices),
        ..Default::default()
    };
    let deps = Deps {
        environment: Some(environment),
        engine: Some(engine.clone()),
        features: features.clone(),
        ..Deps::default()
    };
    host.attach(EngineHooks {
        mcp: Some(mcp::service(&deps, "127.0.0.1:9".parse().unwrap()).unwrap()),
        features,
        ..EngineHooks::default()
    })
    .unwrap();

    let model = json!({"instanceId":"codex","model":"gpt-6-luna"});
    let mut launch = json!({
        "commandId":"launch", "threadId":"t1", "projectId":project, "title":"Main",
        "modelSelection":model, "runtimeMode":"full-access", "interactionMode":"default",
        "workspaceStrategy":{"type":"root"},
        "initialMessage":{"messageId":"m1","text":"hang","attachments":[]}
    });
    if matches!(role, Role::LinkedMain | Role::LinkedChild) {
        launch["linkOrigin"] = json!({"sessionId":"link","label":"Other","access":"full-access"});
    }
    if matches!(role, Role::LinkedChild) {
        launch["delegatedFrom"] =
            json!({"environmentId":"other","threadId":"parent","title":"Parent"});
    }
    let turn = |index| {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame["method"] == "turn/start")
            .nth(index)
            .map(|frame| frame["params"]["additionalContext"].clone())
    };
    engine.launch_thread(launch).await.unwrap();
    until("initial turn", || turn(0).is_some()).await;
    let context = if matches!(role, Role::LocalChild) {
        engine
            .dispatch(
                from_json(json!({
                    "type":"delegated_task.request", "commandId":"d1", "parentThreadId":"t1",
                    "parentRunId":"run:t1:1", "parentNodeId":"node:run:t1:1:root",
                    "task":"hang", "title":"Child", "modelSelection":model,
                    "runtimeMode":"full-access", "interactionMode":"default",
                    "createdBy":"agent", "creationSource":"mcp"
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        until("local child turn", || turn(1).is_some()).await;
        turn(1).unwrap()
    } else {
        turn(0).unwrap()
    };
    engine.shutdown().await;
    context
}

#[tokio::test(flavor = "current_thread")]
async fn codex_main_uses_effective_browser_settings_and_the_reach_to_macs() {
    for (role, settings, browser, macs) in [
        (Role::Main, json!({}), true, Macs::Reached),
        (
            Role::Main,
            json!({"enableDeviceSupport": true, "enableAgentDeviceAccess": true}),
            true,
            Macs::None,
        ),
        (
            Role::Main,
            json!({"enableAgentBrowserAccess":false}),
            false,
            Macs::None,
        ),
        (
            Role::LinkedMain,
            json!({
                "enableAgentBrowserAccess": false,
                "project": {"enableAgentBrowserAccess": true},
                "enableDeviceSupport": false,
                "enableAgentDeviceAccess": false
            }),
            true,
            Macs::Reached,
        ),
        (
            Role::Main,
            json!({
                "enableAgentBrowserAccess": true,
                "project": {"enableAgentBrowserAccess": false},
                "enableDeviceSupport": false,
                "enableAgentDeviceAccess": false
            }),
            false,
            Macs::Reached,
        ),
    ] {
        let context = codex_context(role, settings.clone(), macs).await;
        let visuals = context["conn_orchestration_03"]["value"].as_str().unwrap();
        let tools = context["conn_tools"]["value"].as_str().unwrap_or_default();
        assert_eq!(tools.contains("preview_run"), browser, "tools {settings}");
        assert_eq!(
            visuals.contains("preview_run"),
            browser,
            "visuals {settings}"
        );
        assert_eq!(
            tools.contains("device_open"),
            macs == Macs::Reached,
            "{settings}"
        );
        if !browser {
            assert!(!context.to_string().contains("preview_"), "{settings}");
            assert!(!tools.contains("## Conn browser"), "{settings}");
        }
        assert!(visuals.contains("html_preview") && visuals.contains("html_render"));
        assert!(
            context["conn_orchestration_02"]["value"]
                .as_str()
                .unwrap()
                .contains("request_secret")
        );
    }
}

async fn check_child_context(role: Role) {
    let settings = json!({
        "enableAgentBrowserAccess": true,
        "enableDeviceSupport": true,
        "enableAgentDeviceAccess": true
    });
    let context = codex_context(role, settings, Macs::Reached).await;
    let text = context.to_string();
    for tool in ["preview_", "device_", "request_secret", "html_render"] {
        assert!(!text.contains(tool), "child was told to use {tool}");
    }
    assert!(context.get("conn_tools").is_none());
    assert!(text.contains("html_preview"));
    assert!(text.to_lowercase().contains("ask your parent"));
    assert!(text.contains("schedule_task"));
}

#[tokio::test(flavor = "current_thread")]
async fn codex_local_child_keeps_headless_tools_and_asks_parent_for_desktop() {
    check_child_context(Role::LocalChild).await;
}

#[tokio::test(flavor = "current_thread")]
async fn codex_linked_child_keeps_headless_tools_and_asks_parent_for_desktop() {
    check_child_context(Role::LinkedChild).await;
}
