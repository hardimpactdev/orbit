//! Launching a thread in an existing folder (Phase 2G-3), with the REAL engine and the REAL
//! ACP providers (Grok and Antigravity), over a controlled stand-in agent process. No agent
//! CLI, no network, no account. Needs `node`; a test skips without it.
//!
//! The engine tests use a fake provider and the provider tests start one session. This file
//! joins them: `Engine::launch_thread` with `{"type": "existing_folder", ...}` and
//! `message.dispatch` drive the real `AcpProvider` (Grok) or `AntigravityProvider`, which
//! starts the stand-in as its agent. The stand-in logs its own `process.cwd()` on every line,
//! plus the method, the `cwd` of `session/new`, `session/load` and `session/resume`, and the
//! prompt text. Each test compares the logged folders with the bound folder byte for byte
//! through the whole life of the thread: first turn, a launch retry, a warm follow-up, cold
//! resume on a reopened store, a removed folder, and a shared child.
//!
//! Every scenario runs for three agents, each in its own module so test names stay distinct:
//!
//! - `grok`: the agent offers `loadSession`, so a saved conversation comes back through
//!   `session/load`. Grok opens `session/new` when its process starts.
//! - `antigravity_resume`: the agent offers `sessionCapabilities.resume` (as `agy` does), so a
//!   saved conversation comes back through `session/resume`. Antigravity opens `session/new`
//!   lazily, when the engine asks for the thread, and a cold start sends none.
//! - `antigravity_load`: Antigravity over an agent that offers `loadSession` only, so the
//!   saved conversation comes back through `session/load`.
//!
//! The stand-in never needs a network or a vendor login.

#![expect(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "integration test harness"
)]

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use conn_contract::{ThreadId, from_json, to_json};
use conn_engine::{Engine, EngineConfig, EngineError, ProjectConfig, SqliteEngine};
use conn_provider::Provider;
use conn_provider_acp::{AcpConfig, AcpProvider, AntigravityConfig, AntigravityProvider, GROK};
use serde_json::{Value, json};

/// The text that keeps a stand-in turn open until the engine cancels it.
const HOLD: &str = "HOLD-THIS-TURN-OPEN";
/// The text of a shared child's task, so its prompt is found in the log.
const CHILD_TASK: &str = "child-task-marker";

/// A stand-in ACP agent. Every log line holds the process id and the process folder
/// (`process.cwd()`). Each process owns one session id, so a new process never owns a saved
/// one. A prompt holding [`HOLD`] stays open until `session/cancel`. The agent capabilities
/// come from the test (`__CAPS__`).
const STAND_IN: &str = r#"#!/usr/bin/env node
const fs = require("node:fs");
const LOG = __LOG__;
const log = (entry) =>
  fs.appendFileSync(LOG, `${JSON.stringify({ pid: process.pid, processCwd: process.cwd(), ...entry })}\n`);
const write = (o) => process.stdout.write(`${JSON.stringify(o)}\n`);
const sessionId = `stub-session-${process.pid}`;
const held = [];
let chunk = 0;
log({ kind: "start", argv: process.argv.slice(2) });
require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (msg.method === "session/cancel" && msg.id === undefined) {
    log({ kind: "cancel" });
    for (const id of held.splice(0)) write({ jsonrpc: "2.0", id, result: { stopReason: "cancelled" } });
    return;
  }
  if (msg.method === undefined || msg.id === undefined) return;
  const text = (msg.params?.prompt ?? []).map((b) => b?.text ?? "").join("\n");
  log({ kind: "request", method: msg.method, cwd: msg.params?.cwd ?? null,
        sessionId: msg.params?.sessionId ?? null, text });
  let result = {};
  if (msg.method === "initialize")
    result = { protocolVersion: 1, agentCapabilities: __CAPS__ };
  else if (msg.method === "session/new") result = { sessionId };
  else if (msg.method === "session/prompt") {
    if (text.includes("__HOLD__")) { held.push(msg.id); return; }
    chunk += 1;
    write({ jsonrpc: "2.0", method: "session/update", params: { sessionId: msg.params?.sessionId ?? sessionId,
      update: { sessionUpdate: "agent_message_chunk", messageId: `stub-message-${process.pid}-${chunk}`,
                content: { type: "text", text: "done" } } } });
    result = { stopReason: "end_turn" };
  }
  write({ jsonrpc: "2.0", id: msg.id, result });
});
process.stdin.on("end", () => process.exit(0));
"#;

/// Which real provider runs, and what its stand-in agent offers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Agent {
    /// Grok over an agent that offers `loadSession`.
    Grok,
    /// Antigravity over an agent that offers `session/resume` (and `loadSession`).
    Antigravity,
    /// Antigravity over an agent that offers `loadSession` only.
    AntigravityLoad,
}

impl Agent {
    fn label(self) -> &'static str {
        match self {
            Self::Grok => "grok",
            Self::Antigravity => "agy-resume",
            Self::AntigravityLoad => "agy-load",
        }
    }

    /// The provider instance id of the selection.
    fn instance(self) -> &'static str {
        match self {
            Self::Grok => "grok",
            Self::Antigravity | Self::AntigravityLoad => "antigravity",
        }
    }

    /// The default model of each flavor, so no model switch goes out.
    fn model(self) -> &'static str {
        match self {
            Self::Grok => "grok-build",
            Self::Antigravity | Self::AntigravityLoad => "antigravity-default",
        }
    }

    /// The executable name. `grok` is a provider CLI name, so the spawn guard needs the
    /// stand-in to sit under the temp folder, as it does.
    fn binary(self) -> &'static str {
        match self {
            Self::Grok => "grok",
            Self::Antigravity | Self::AntigravityLoad => "agy",
        }
    }

    /// The `agentCapabilities` of `initialize`, as JavaScript text.
    fn capabilities(self) -> &'static str {
        match self {
            Self::Grok | Self::AntigravityLoad => r#"{ loadSession: true }"#,
            Self::Antigravity => r#"{ loadSession: true, sessionCapabilities: { resume: {} } }"#,
        }
    }

    /// The method that brings a saved conversation back on a cold start.
    fn resume_method(self) -> &'static str {
        match self {
            Self::Antigravity => "session/resume",
            Self::Grok | Self::AntigravityLoad => "session/load",
        }
    }

    /// The method a cold start must not use.
    fn other_resume_method(self) -> &'static str {
        match self {
            Self::Antigravity => "session/load",
            Self::Grok | Self::AntigravityLoad => "session/resume",
        }
    }

    /// Antigravity opens `session/new` when the engine asks for the thread, not at start.
    fn lazy_session_new(self) -> bool {
        self != Self::Grok
    }
}

fn node_available() -> bool {
    Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Runs `git` in `dir` with a fixed identity, no hooks, no signing and no system config.
fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A git repository at `dir` on `main` with one commit, as its canonical path.
fn git_repo(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    git_in(dir, &["init", "-q", "-b", "main"]);
    git_in(dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
    std::fs::canonicalize(dir).unwrap()
}

/// A linked worktree of `root` at `path` on a new branch named after its folder.
fn worktree_add(root: &Path, path: &Path) -> PathBuf {
    let branch = path.file_name().unwrap().to_str().unwrap();
    git_in(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            path.to_str().unwrap(),
        ],
    );
    std::fs::canonicalize(path).unwrap()
}

/// One temp tree: a registered project (a git repository), a stand-in agent and its log, and
/// the engine store. `open` makes a new engine and a new provider on the same store, so a
/// second call is a server restart. Removed on drop.
struct Rig {
    agent: Agent,
    base: PathBuf,
    root: PathBuf,
    binary: PathBuf,
    log: PathBuf,
    project: String,
}

impl Rig {
    fn new(agent: Agent, name: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "conn-folder-engine-acp-{}-{name}-{}",
            agent.label(),
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let root = git_repo(&base.join("project"));
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join(agent.binary());
        let log = bin.join("agent.log");
        let script = STAND_IN
            .replace("__LOG__", &serde_json::to_string(&log).unwrap())
            .replace("__CAPS__", agent.capabilities())
            .replace("__HOLD__", HOLD);
        conn_support::test_util::executable(&binary, &script).unwrap();
        Self {
            project: SqliteEngine::project_id_for(&root.to_string_lossy()),
            agent,
            base,
            root,
            binary,
            log,
        }
    }

    /// The real provider of the rig's agent, over the stand-in. Antigravity keeps its profile
    /// in a state folder of its own below the rig.
    fn provider(&self) -> Arc<dyn Provider> {
        match self.agent {
            Agent::Grok => Arc::new(AcpProvider::new(
                "grok".into(),
                &GROK,
                AcpConfig {
                    binary: self.binary.display().to_string(),
                    model_manifest: conn_provider::testing::hub_catalog("grok", "grok-build"),
                    ..AcpConfig::default()
                },
            )),
            Agent::Antigravity | Agent::AntigravityLoad => {
                Arc::new(AntigravityProvider::for_instance(
                    "antigravity".into(),
                    AntigravityConfig {
                        state_dir: self.base.join("state"),
                        attachments_dir: None,
                        self_command: Some("/conn-server".into()),
                        model_manifest: Default::default(),
                        status_notifier: Default::default(),
                        tool_results: None,
                    },
                    Some(&json!({
                        "enabled": true,
                        "config": {"binaryPath": self.binary.display().to_string()},
                    })),
                ))
            }
        }
    }

    /// An engine with the folder-launch switch on, over the real provider that starts the
    /// stand-in.
    fn open(&self) -> SqliteEngine {
        self.open_with_switch(true)
    }

    /// [`Rig::open`] with the folder-launch switch `on` or off, on the same store.
    fn open_with_switch(&self, on: bool) -> SqliteEngine {
        let mut config = EngineConfig::new(self.base.join("engine.sqlite"));
        config.home = Some(self.base.join("home"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: self.root.to_string_lossy().into_owned(),
        }];
        config.providers = vec![self.provider()];
        config.folder_launch = on;
        SqliteEngine::open(config).expect("the engine opens")
    }

    /// `rel` made as a directory under the rig's `folders`, as its path text.
    fn dir(&self, rel: &str) -> String {
        let path = self.base.join("folders").join(rel);
        std::fs::create_dir_all(&path).unwrap();
        path.to_str().unwrap().to_owned()
    }

    /// `rel` under the rig's `folders`, not made.
    fn path(&self, rel: &str) -> String {
        self.base
            .join("folders")
            .join(rel)
            .to_str()
            .unwrap()
            .to_owned()
    }

    /// The model selection of the rig's agent.
    fn selection(&self) -> Value {
        json!({"instanceId": self.agent.instance(), "model": self.agent.model()})
    }

    /// A launch of thread `id` (also its command id) into `folder`, as a client sends it.
    fn launch(&self, id: &str, text: &str, folder: &str) -> Value {
        json!({
            "commandId": id, "threadId": id, "projectId": self.project, "title": "Launched",
            "modelSelection": self.selection(),
            "runtimeMode": "full-access", "interactionMode": "default",
            "workspaceStrategy": {"type": "existing_folder", "folderPath": folder},
            "initialMessage": {"messageId": format!("m-{id}"), "text": text, "attachments": []},
        })
    }

    /// The stand-in's log lines so far.
    fn entries(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// The number of log lines now: a mark for [`Rig::since`].
    fn mark(&self) -> usize {
        self.entries().len()
    }

    /// The log lines after `mark`.
    fn since(&self, mark: usize) -> Vec<Value> {
        self.entries().split_off(mark)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn message(thread: &str, command: &str, text: &str) -> Value {
    json!({
        "type": "message.dispatch", "commandId": command, "threadId": thread,
        "messageId": format!("message:{command}"), "text": text, "attachments": [],
        "dispatchMode": {"type": "start_immediately"}, "createdBy": "user", "creationSource": "web",
    })
}

async fn dispatch(engine: &SqliteEngine, command: Value) {
    match engine.dispatch(from_json(command).unwrap()).await {
        Ok(_) => {}
        Err(EngineError::Rejected(e)) => panic!("rejected: {}", to_json(&e)),
        Err(EngineError::Internal(e)) => panic!("internal: {e}"),
    }
}

/// A launch that must be accepted, with the engine's refusal in the failure text.
async fn accepted(engine: &SqliteEngine, input: Value) -> Value {
    match engine.launch_thread(input).await {
        Ok(launched) => launched,
        Err(EngineError::Rejected(e)) => panic!("the launch was refused: {}", e["message"]),
        Err(EngineError::Internal(e)) => panic!("the launch failed: {e}"),
    }
}

/// A launch that must be refused: the engine's text.
async fn refusal(engine: &SqliteEngine, input: Value) -> String {
    match engine.launch_thread(input).await {
        Err(EngineError::Rejected(e)) => e["message"].as_str().unwrap_or_default().to_owned(),
        Ok(_) => panic!("expected a refusal, got a launch"),
        Err(EngineError::Internal(e)) => panic!("expected a refusal, got {e}"),
    }
}

async fn projection(engine: &SqliteEngine, thread: &str) -> Value {
    engine
        .get_thread_projection(ThreadId(thread.to_owned()))
        .await
        .unwrap()
}

async fn shell_threads(engine: &SqliteEngine) -> Value {
    to_json(&engine.shell_snapshot().await.unwrap())["threads"].clone()
}

/// Waits until run `run` of `thread` ends, and checks it ended as `want`.
async fn wait_run(engine: &SqliteEngine, thread: &str, run: &str, want: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(p) = engine
            .get_thread_projection(ThreadId(thread.to_owned()))
            .await
            && let Some(r) = p["runs"]
                .as_array()
                .and_then(|runs| runs.iter().find(|r| r["id"] == run))
        {
            let status = r["status"].as_str().unwrap_or_default();
            if ["completed", "failed", "interrupted", "cancelled"].contains(&status) {
                assert_eq!(status, want, "run {run} of {thread}: {p}");
                return p;
            }
        }
        assert!(
            Instant::now() < deadline,
            "run {run} of {thread} never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn same(value: &Value, folder: &str) -> bool {
    value.as_str().map(str::as_bytes) == Some(folder.as_bytes())
}

/// Every log line of `seen` has the agent's process folder `folder`, and every `session/new`,
/// `session/load` and `session/resume` names it. The lines must not be empty.
fn assert_all_in(seen: &[Value], folder: &str, label: &str) {
    assert!(!seen.is_empty(), "{label}: the agent logged nothing");
    for entry in seen {
        assert!(
            same(&entry["processCwd"], folder),
            "{label}: the agent's process folder is {}, not {folder}: {entry}",
            entry["processCwd"]
        );
        if ["session/new", "session/load", "session/resume"]
            .iter()
            .any(|method| entry["method"] == *method)
        {
            assert!(
                same(&entry["cwd"], folder),
                "{label}: {} cwd is {}, not {folder}",
                entry["method"],
                entry["cwd"]
            );
        }
    }
}

fn of_kind<'a>(seen: &'a [Value], kind: &str) -> Vec<&'a Value> {
    seen.iter().filter(|e| e["kind"] == kind).collect()
}

fn requests<'a>(seen: &'a [Value], method: &str) -> Vec<&'a Value> {
    seen.iter()
        .filter(|e| e["kind"] == "request" && e["method"] == method)
        .collect()
}

/// The prompts of `seen` that hold `text`.
fn prompts_with<'a>(seen: &'a [Value], text: &str) -> Vec<&'a Value> {
    requests(seen, "session/prompt")
        .into_iter()
        .filter(|e| e["text"].as_str().is_some_and(|t| t.contains(text)))
        .collect()
}

/// The stored thread is bound to exactly `folder`: no managed checkout, no branch.
fn assert_bound(p: &Value, folder: &str, project: &str) {
    assert_eq!(p["thread"]["folderPath"], json!(folder), "stored folder");
    assert!(p["thread"]["worktreePath"].is_null(), "no worktree path");
    assert!(p["thread"]["branch"].is_null(), "no branch");
    assert_eq!(p["thread"]["projectId"], json!(project), "launch project");
}

/// The whole life of one launch into `folder`: the first turn, a retry of the launch, a
/// follow-up on the warm session, and a cold resume on a reopened store. The agent's own
/// folder is `folder` at every step.
async fn lifecycle(rig: &Rig, id: &str, folder: &str) {
    let agent = rig.agent;
    let (run1, run2, run3) = (
        format!("run:{id}:1"),
        format!("run:{id}:2"),
        format!("run:{id}:3"),
    );

    // First turn: a new agent process starts in the folder and opens its session there.
    let mark = rig.mark();
    let engine = rig.open();
    let input = rig.launch(id, "hi first", folder);
    let launched = accepted(&engine, input.clone()).await;
    assert_eq!(launched["threadId"], id);
    let p = wait_run(&engine, id, &run1, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_all_in(&seen, folder, &format!("{id} first turn"));
    let starts = of_kind(&seen, "start");
    assert_eq!(starts.len(), 1, "{id}: one agent process: {seen:?}");
    assert_eq!(requests(&seen, "session/new").len(), 1, "{id}: {seen:?}");
    for method in ["session/load", "session/resume"] {
        assert!(requests(&seen, method).is_empty(), "{id}: {seen:?}");
    }
    assert!(
        !prompts_with(&seen, "hi first").is_empty(),
        "{id}: the first prompt reached the agent: {seen:?}"
    );
    let first_pid = starts[0]["pid"].clone();

    // The same launch again (a client retry) replays: no second thread or run, and the agent
    // sees nothing: no process, no session, no prompt.
    let threads = shell_threads(&engine).await.as_array().unwrap().len();
    let mark = rig.mark();
    let again = accepted(&engine, input).await;
    assert_eq!(again["threadId"], id, "{id}: the retry names the thread");
    let p = projection(&engine, id).await;
    assert_eq!(
        p["runs"].as_array().map(Vec::len),
        Some(1),
        "{id}: a retry makes no second run: {p}"
    );
    assert_bound(&p, folder, &rig.project);
    assert_eq!(
        shell_threads(&engine).await.as_array().unwrap().len(),
        threads,
        "{id}: a retry makes no thread"
    );
    let seen = rig.since(mark);
    assert!(
        of_kind(&seen, "start").is_empty(),
        "{id}: the retry started a process: {seen:?}"
    );
    for method in [
        "session/new",
        "session/load",
        "session/resume",
        "session/prompt",
    ] {
        assert!(
            requests(&seen, method).is_empty(),
            "{id}: the retry sent {method}: {seen:?}"
        );
    }

    // Follow-up on the same, warm session: no new process, no new session, still in the folder.
    let mark = rig.mark();
    dispatch(&engine, message(id, &format!("{id}:follow"), "again warm")).await;
    let p = wait_run(&engine, id, &run2, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_all_in(&seen, folder, &format!("{id} warm turn"));
    assert!(
        of_kind(&seen, "start").is_empty(),
        "{id}: the warm turn started a process: {seen:?}"
    );
    for method in ["session/new", "session/load", "session/resume"] {
        assert!(
            requests(&seen, method).is_empty(),
            "{id}: the warm turn sent {method}: {seen:?}"
        );
    }
    assert!(
        !prompts_with(&seen, "again warm").is_empty(),
        "{id}: the warm prompt reached the agent: {seen:?}"
    );
    engine.shutdown().await;
    drop(engine);

    // A restart on the same store: a new provider and a new agent process resume in the folder.
    let mark = rig.mark();
    let engine = rig.open();
    dispatch(&engine, message(id, &format!("{id}:cold"), "after restart")).await;
    let p = wait_run(&engine, id, &run3, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_all_in(&seen, folder, &format!("{id} cold resume"));
    let starts = of_kind(&seen, "start");
    assert_eq!(starts.len(), 1, "{id}: a new agent process: {seen:?}");
    assert_ne!(starts[0]["pid"], first_pid, "{id}: not the first process");
    // The saved conversation comes back once, by the method the agent offers, and by no other.
    let method = agent.resume_method();
    assert_eq!(
        requests(&seen, method).len(),
        1,
        "{id}: the saved conversation comes back through {method} once: {seen:?}"
    );
    assert!(
        requests(&seen, agent.other_resume_method()).is_empty(),
        "{id}: the cold start used the wrong method: {seen:?}"
    );
    for load in requests(&seen, method) {
        assert_eq!(
            load["sessionId"].as_str(),
            Some(format!("stub-session-{first_pid}").as_str()),
            "{id}: the cold start names the saved conversation"
        );
    }
    if agent.lazy_session_new() {
        // Antigravity opens `session/new` only for a thread with no saved conversation.
        assert!(
            requests(&seen, "session/new").is_empty(),
            "{id}: a cold start made a new session: {seen:?}"
        );
    }
    assert!(
        !prompts_with(&seen, "after restart").is_empty(),
        "{id}: the cold prompt reached the agent: {seen:?}"
    );
    assert_bound(&projection(&engine, id).await, folder, &rig.project);
    engine.shutdown().await;
    drop(engine);
}

/// A plain folder, then a second plain folder, on one store: each thread's agent runs in its
/// own folder through every phase, and the project root gains nothing.
async fn two_plain_folders(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "two-plain");
    let (a, b) = (rig.dir("plain/a"), rig.dir("plain/b"));
    assert_ne!(a, b);
    lifecycle(&rig, "l-a", &a).await;
    lifecycle(&rig, "l-b", &b).await;
    assert_eq!(
        git_in(&rig.root, &["status", "--porcelain", "--ignored"]),
        ""
    );
    assert_eq!(std::fs::read_dir(&a).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&b).unwrap().count(), 0);
}

/// A folder nested inside a Git repository: the agent runs in the nested folder, not in the
/// repository root, and the repository gains no worktree.
async fn nested_git_folder(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "nested-git");
    let outer = git_repo(Path::new(&rig.dir("outer")));
    let nested = rig.dir("outer/sub/inner");
    assert_ne!(nested, outer.to_str().unwrap());
    let before = git_in(&outer, &["worktree", "list", "--porcelain"]);
    lifecycle(&rig, "l-nested", &nested).await;
    assert_eq!(git_in(&outer, &["worktree", "list", "--porcelain"]), before);
    assert!(!outer.join(".git/worktrees").exists());
}

/// An existing `git worktree add` worktree of the project binds as a folder: the agent runs in
/// the worktree, the thread stores `folderPath` and no `worktreePath`, and no worktree is made.
async fn existing_worktree(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "worktree");
    let linked = worktree_add(&rig.root, &rig.base.join("project-linked"));
    let before = git_in(&rig.root, &["worktree", "list", "--porcelain"]);
    lifecycle(&rig, "l-linked", linked.to_str().unwrap()).await;
    assert_eq!(
        git_in(&rig.root, &["worktree", "list", "--porcelain"]),
        before
    );
}

/// A missing target is refused before anything starts: no thread, no run, no folder, and the
/// agent is never started (the log gains nothing), before and after a valid launch.
async fn missing_target(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "missing");
    let missing = rig.path("not/there/yet");
    let engine = rig.open();

    let text = refusal(&engine, rig.launch("r-1", "hi", &missing)).await;
    assert!(text.contains("does not exist"), "{text}");
    assert!(
        rig.entries().is_empty(),
        "no agent process started: {:?}",
        rig.entries()
    );
    assert!(shell_threads(&engine).await.as_array().unwrap().is_empty());
    assert!(
        engine
            .get_thread_projection(ThreadId("r-1".into()))
            .await
            .is_err()
    );
    assert!(engine.working_threads().await.unwrap().is_empty());

    // After a valid launch, a refused one still changes nothing.
    let ok = rig.dir("ok");
    accepted(&engine, rig.launch("ok-1", "hi", &ok)).await;
    wait_run(&engine, "ok-1", "run:ok-1:1", "completed").await;
    let log = rig.entries();
    let threads = shell_threads(&engine).await;
    assert_eq!(threads.as_array().unwrap().len(), 1);
    let text = refusal(&engine, rig.launch("r-2", "hi", &missing)).await;
    assert!(text.contains("does not exist"), "{text}");
    assert_eq!(
        rig.entries(),
        log,
        "a refused launch wrote to the agent log"
    );
    assert_eq!(shell_threads(&engine).await, threads);
    assert!(
        engine
            .get_thread_projection(ThreadId("r-2".into()))
            .await
            .is_err()
    );
    assert!(engine.working_threads().await.unwrap().is_empty());
    assert!(!Path::new(&missing).exists(), "the target stays missing");
    assert!(
        !Path::new(&rig.path("not")).exists(),
        "no parent of it was made"
    );
    engine.shutdown().await;
}

/// A folder removed after a valid launch stops the next turn on the warm session and after a
/// restart. The saved binding stays, the agent logs nothing new (no process, no session, no
/// prompt) and the folder is not made again.
async fn removed_folder(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "removed");
    let folder = rig.dir("work");
    let engine = rig.open();
    accepted(&engine, rig.launch("l1", "hi", &folder)).await;
    let p = wait_run(&engine, "l1", "run:l1:1", "completed").await;
    assert_bound(&p, &folder, &rig.project);
    assert_all_in(&rig.entries(), &folder, "first turn");

    // Warm: the session is open, then the folder is gone.
    std::fs::remove_dir_all(&folder).unwrap();
    let mark = rig.mark();
    dispatch(&engine, message("l1", "l1:warm", "again warm")).await;
    let p = wait_run(&engine, "l1", "run:l1:2", "failed").await;
    assert_bound(&p, &folder, &rig.project);
    assert!(
        rig.since(mark).is_empty(),
        "the warm turn reached the agent: {:?}",
        rig.since(mark)
    );
    assert!(!Path::new(&folder).exists(), "the folder was made again");
    assert_eq!(shell_threads(&engine).await[0]["folderPath"], json!(folder));
    engine.shutdown().await;
    drop(engine);

    // Cold: a restart on the same store, the folder still gone.
    let mark = rig.mark();
    let engine = rig.open();
    dispatch(&engine, message("l1", "l1:cold", "after restart")).await;
    let p = wait_run(&engine, "l1", "run:l1:3", "failed").await;
    assert_bound(&p, &folder, &rig.project);
    assert!(
        rig.since(mark).is_empty(),
        "the cold turn started an agent: {:?}",
        rig.since(mark)
    );
    assert!(!Path::new(&folder).exists(), "the folder was made again");
    assert_eq!(shell_threads(&engine).await[0]["folderPath"], json!(folder));
    engine.shutdown().await;
}

/// A shared child of a running bound thread inherits the folder: its own agent process starts
/// there, opens its session there and gets the child's task there. The parent stays open on a
/// held prompt (the stand-in holds a turn that holds the marker until cancelled).
async fn shared_child(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "child");
    let folder = rig.dir("work");
    let engine = rig.open();
    accepted(&engine, rig.launch("t1", HOLD, &folder)).await;

    // The parent's turn is on the wire and its run is running.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let running = projection(&engine, "t1").await["runs"][0]["status"] == "running";
        if running && !prompts_with(&rig.entries(), HOLD).is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "the parent's turn never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_all_in(&rig.entries(), &folder, "parent");

    let mark = rig.mark();
    dispatch(
        &engine,
        json!({
            "type": "delegated_task.request", "commandId": "d1", "parentThreadId": "t1",
            "parentRunId": "run:t1:1", "parentNodeId": "node:run:t1:1:root", "task": CHILD_TASK,
            "title": "Helper",
            "modelSelection": rig.selection(),
            "runtimeMode": "full-access", "interactionMode": "default",
            "createdBy": "agent", "creationSource": "mcp",
        }),
    )
    .await;
    let child = "thread:delegated-task:d1";
    let p = wait_run(&engine, child, &format!("run:{child}:1"), "completed").await;
    assert_bound(&p, &folder, &rig.project);
    assert_bound(&projection(&engine, "t1").await, &folder, &rig.project);

    let seen = rig.since(mark);
    assert_all_in(&seen, &folder, "shared child");
    assert_eq!(
        of_kind(&seen, "start").len(),
        1,
        "the child has its own agent process: {seen:?}"
    );
    assert!(
        !prompts_with(&seen, CHILD_TASK).is_empty(),
        "the child's task reached its agent: {seen:?}"
    );
    assert!(
        !requests(&seen, "session/new").is_empty(),
        "the child opened a session: {seen:?}"
    );
    // The parent is still open: only its own prompt is held.
    assert_eq!(
        projection(&engine, "t1").await["runs"][0]["status"],
        "running"
    );
    // The engine is dropped without a shutdown: the held parent turn is not waited for. The
    // provider's agents stop with it.
    drop(engine);
}

/// The `thread.create` of batch child `index` of `parent`, as `create_threads` builds it
/// (`conn-mcp/src/tools/create_threads.rs`): the parent's project, no branch and no worktree
/// path, created by an agent through MCP, with a first message that names the sending thread.
fn batch_child(rig: &Rig, parent: &Value, index: usize, prompt: &str) -> Value {
    json!({
        "type": "thread.create", "commandId": format!("batch:{index}"),
        "threadId": format!("thread:mcp:batch:{index}"),
        "projectId": parent["thread"]["projectId"], "title": format!("Batch {index}"),
        "modelSelection": rig.selection(),
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": null, "worktreePath": null,
        "createdBy": "agent", "creationSource": "mcp",
        "initialMessage": {
            "senderThreadId": "p1",
            "messageId": format!("message:mcp:batch:{index}"),
            "text": prompt, "attachments": [],
        },
    })
}

/// A batch child created through the engine's folder path. The refusal text, or `None` when
/// the engine accepted it.
async fn create_in_folder(engine: &SqliteEngine, command: Value, folder: &str) -> Option<String> {
    match engine
        .create_thread_in_folder(from_json(command).unwrap(), folder.to_owned())
        .await
    {
        Ok(_) => None,
        Err(EngineError::Rejected(e)) => Some(to_json(&e).to_string()),
        Err(EngineError::Internal(e)) => panic!("internal: {e}"),
    }
}

/// A bound parent whose first turn completed: the engine (switch on) and the parent's
/// projection. The parent is `p1`, and the sender of every batch child.
async fn finished_parent(rig: &Rig, folder: &str) -> (SqliteEngine, Value) {
    let engine = rig.open();
    accepted(&engine, rig.launch("p1", "hi parent", folder)).await;
    let p = wait_run(&engine, "p1", "run:p1:1", "completed").await;
    assert_bound(&p, folder, &rig.project);
    assert_all_in(&rig.entries(), folder, "parent");
    (engine, p)
}

/// Two batch children of a bound parent start in the parent's folder: each has its own agent
/// process, whose own folder is the bound folder byte for byte, and opens its session there.
async fn batch_children(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "batch");
    let folder = rig.dir("work");
    let (engine, parent) = finished_parent(&rig, &folder).await;
    let parent_processes = of_kind(&rig.entries(), "start").len();
    assert_eq!(parent_processes, 1, "the parent has one agent process");

    let mark = rig.mark();
    let markers = ["batch-marker-a", "batch-marker-b"];
    for (index, marker) in markers.iter().enumerate() {
        let command = batch_child(&rig, &parent, index, marker);
        assert_eq!(create_in_folder(&engine, command, &folder).await, None);
    }
    for index in 0..markers.len() {
        let child = format!("thread:mcp:batch:{index}");
        let p = wait_run(&engine, &child, &format!("run:{child}:1"), "completed").await;
        assert_bound(&p, &folder, &rig.project);
        assert_eq!(p["thread"]["createdBy"], "agent");
        assert_eq!(p["thread"]["creationSource"], "mcp");
    }
    assert_bound(&projection(&engine, "p1").await, &folder, &rig.project);

    let seen = rig.since(mark);
    assert_all_in(&seen, &folder, "batch children");
    assert_eq!(
        of_kind(&seen, "start").len(),
        2,
        "each child has its own agent process: {seen:?}"
    );
    assert_eq!(
        requests(&seen, "session/new").len(),
        2,
        "each child opened a session: {seen:?}"
    );
    for method in ["session/load", "session/resume"] {
        assert!(requests(&seen, method).is_empty(), "{seen:?}");
    }
    for marker in markers {
        assert_eq!(
            prompts_with(&seen, marker).len(),
            1,
            "the task {marker} reached an agent once: {seen:?}"
        );
    }
    assert_eq!(shell_threads(&engine).await.as_array().unwrap().len(), 3);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    engine.shutdown().await;
}

/// With the switch off, a batch child of a bound parent is refused: no thread, no run, no agent
/// process, no session and no prompt. The parent's saved binding stays.
async fn batch_child_switch_off(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "batch-off");
    let folder = rig.dir("work");
    let (engine, parent) = finished_parent(&rig, &folder).await;
    engine.shutdown().await;
    drop(engine);

    let mark = rig.mark();
    let engine = rig.open_with_switch(false);
    let threads = shell_threads(&engine).await;
    assert_eq!(threads.as_array().unwrap().len(), 1);
    for index in 0..2 {
        let command = batch_child(&rig, &parent, index, "batch-marker-off");
        let text = create_in_folder(&engine, command, &folder)
            .await
            .expect("a batch child is refused with the switch off");
        assert!(
            text.contains(conn_engine::directory::FOLDER_LAUNCH_OFF),
            "{text}"
        );
        assert!(
            engine
                .get_thread_projection(ThreadId(format!("thread:mcp:batch:{index}")))
                .await
                .is_err(),
            "a refused child made a thread"
        );
    }
    assert_eq!(shell_threads(&engine).await, threads);
    assert!(engine.working_threads().await.unwrap().is_empty());
    assert!(
        rig.since(mark).is_empty(),
        "a refused child reached an agent: {:?}",
        rig.since(mark)
    );
    assert_bound(&projection(&engine, "p1").await, &folder, &rig.project);
    engine.shutdown().await;
}

/// After the parent's folder is replaced by a symlink to another folder, a batch child is
/// refused (the engine binds the exact folder, never the one a link resolves to): no thread, no
/// run, no agent process, and nothing is written to either folder.
async fn batch_child_after_symlink(agent: Agent) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new(agent, "batch-link");
    let folder = rig.dir("work");
    let elsewhere = rig.dir("elsewhere");
    let (engine, parent) = finished_parent(&rig, &folder).await;

    std::fs::remove_dir_all(&folder).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
    let threads = shell_threads(&engine).await;
    assert_eq!(threads.as_array().unwrap().len(), 1);
    let mark = rig.mark();
    for index in 0..2 {
        let command = batch_child(&rig, &parent, index, "batch-marker-link");
        let text = create_in_folder(&engine, command, &folder)
            .await
            .expect("a batch child is refused after the folder became a link");
        assert!(text.contains("now resolves to"), "{text}");
        assert!(
            engine
                .get_thread_projection(ThreadId(format!("thread:mcp:batch:{index}")))
                .await
                .is_err(),
            "a refused child made a thread"
        );
    }
    assert_eq!(shell_threads(&engine).await, threads);
    assert!(
        rig.since(mark).is_empty(),
        "a refused child reached an agent: {:?}",
        rig.since(mark)
    );
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert!(
        std::fs::symlink_metadata(&folder)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link stays"
    );
    engine.shutdown().await;
}

/// The same scenarios for each agent, in a module of its own: `grok::…`,
/// `antigravity_resume::…` and `antigravity_load::…`.
macro_rules! scenarios {
    ($module:ident, $agent:expr) => {
        mod $module {
            use super::{
                Agent, batch_child_after_symlink, batch_child_switch_off, batch_children,
                existing_worktree, missing_target, nested_git_folder, removed_folder, shared_child,
                two_plain_folders,
            };

            #[tokio::test(flavor = "current_thread")]
            async fn two_batch_children_run_their_own_real_agent_in_the_parent_folder() {
                batch_children($agent).await;
            }

            #[tokio::test(flavor = "current_thread")]
            async fn a_batch_child_with_the_switch_off_is_refused_and_starts_no_agent() {
                batch_child_switch_off($agent).await;
            }

            #[tokio::test(flavor = "current_thread")]
            async fn a_batch_child_after_the_folder_became_a_symlink_is_refused() {
                batch_child_after_symlink($agent).await;
            }

            #[tokio::test(flavor = "current_thread")]
            async fn two_plain_folders_each_run_the_real_agent_in_their_own_folder() {
                two_plain_folders($agent).await;
            }

            #[tokio::test(flavor = "current_thread")]
            async fn a_folder_nested_in_a_git_repository_runs_the_real_agent_there() {
                nested_git_folder($agent).await;
            }

            #[tokio::test(flavor = "current_thread")]
            async fn an_existing_worktree_runs_the_real_agent_in_that_worktree() {
                existing_worktree($agent).await;
            }

            #[tokio::test(flavor = "current_thread")]
            async fn a_missing_target_is_refused_and_starts_no_agent() {
                missing_target($agent).await;
            }

            #[tokio::test(flavor = "current_thread")]
            async fn a_removed_folder_stops_warm_and_cold_turns_before_the_agent_starts() {
                removed_folder($agent).await;
            }

            #[tokio::test(flavor = "current_thread")]
            async fn a_shared_child_runs_its_own_real_agent_in_the_parent_folder() {
                shared_child($agent).await;
            }
        }
    };
}

scenarios!(grok, Agent::Grok);
scenarios!(antigravity_resume, Agent::Antigravity);
scenarios!(antigravity_load, Agent::AntigravityLoad);
