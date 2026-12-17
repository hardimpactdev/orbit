//! Launching a thread in an existing folder (Phase 2G-3), with the REAL engine and the REAL
//! Grok/ACP provider, over a controlled stand-in agent process. No agent CLI, no network, no
//! account. Needs `node`; a test skips without it.
//!
//! The engine tests use a fake provider and the provider tests start one session. This file
//! joins them: `Engine::launch_thread` with `{"type": "existing_folder", ...}` and
//! `message.dispatch` drive the real `AcpProvider`, which starts the stand-in as its agent.
//! The stand-in logs its own `process.cwd()` on every line, plus the method, the `cwd` of
//! `session/new` and `session/load`, and the prompt text. Each test compares the logged
//! folders with the bound folder byte for byte through the whole life of the thread: first
//! turn, warm follow-up, cold resume on a reopened store, a removed folder, and a shared child.
//!
//! The stand-in advertises `loadSession` only, so a saved conversation comes back through
//! `session/load`. It never needs a network or a vendor login.

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use conn_contract::{ThreadId, from_json, to_json};
use conn_engine::{Engine, EngineConfig, EngineError, ProjectConfig, SqliteEngine};
use conn_provider::Provider;
use conn_provider_acp::{AcpConfig, AcpProvider, GROK};
use serde_json::{Value, json};

/// The text that keeps a stand-in turn open until the engine cancels it.
const HOLD: &str = "HOLD-THIS-TURN-OPEN";
/// The text of a shared child's task, so its prompt is found in the log.
const CHILD_TASK: &str = "child-task-marker";

/// A stand-in ACP agent. Every log line holds the process id and the process folder
/// (`process.cwd()`). Each process owns one session id, so a new process never owns a saved
/// one. A prompt holding [`HOLD`] stays open until `session/cancel`.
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
    result = { protocolVersion: 1, agentCapabilities: { loadSession: true } };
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
    base: PathBuf,
    root: PathBuf,
    binary: PathBuf,
    log: PathBuf,
    project: String,
}

impl Rig {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "conn-folder-engine-acp-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let root = git_repo(&base.join("project"));
        // The executable is named `grok`, a provider CLI name, so the spawn guard needs the
        // stand-in to sit under the temp folder, as it does.
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join("grok");
        let log = bin.join("agent.log");
        let script = STAND_IN
            .replace("__LOG__", &serde_json::to_string(&log).unwrap())
            .replace("__HOLD__", HOLD);
        conn_support::test_util::executable(&binary, &script).unwrap();
        Self {
            project: SqliteEngine::project_id_for(&root.to_string_lossy()),
            base,
            root,
            binary,
            log,
        }
    }

    /// An engine with the folder-launch switch on, over the real Grok/ACP provider that
    /// starts the stand-in.
    fn open(&self) -> SqliteEngine {
        let provider: Arc<dyn Provider> = Arc::new(AcpProvider::new(
            "grok".into(),
            &GROK,
            AcpConfig {
                binary: self.binary.display().to_string(),
                ..AcpConfig::default()
            },
        ));
        let mut config = EngineConfig::new(self.base.join("engine.sqlite"));
        config.home = Some(self.base.join("home"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: self.root.to_string_lossy().into_owned(),
        }];
        config.providers = vec![provider];
        config.folder_launch = true;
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

    /// A launch of thread `id` (also its command id) into `folder`, as a client sends it.
    fn launch(&self, id: &str, text: &str, folder: &str) -> Value {
        json!({
            "commandId": id, "threadId": id, "projectId": self.project, "title": "Launched",
            "modelSelection": {"instanceId": "grok", "model": "grok-build"},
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

/// Every log line of `seen` has the agent's process folder `folder`, and every `session/new`
/// and `session/load` names it. The lines must not be empty.
fn assert_all_in(seen: &[Value], folder: &str, label: &str) {
    assert!(!seen.is_empty(), "{label}: the agent logged nothing");
    for entry in seen {
        assert!(
            same(&entry["processCwd"], folder),
            "{label}: the agent's process folder is {}, not {folder}: {entry}",
            entry["processCwd"]
        );
        if entry["method"] == "session/new" || entry["method"] == "session/load" {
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

/// The whole life of one launch into `folder`: the first turn, a follow-up on the warm session,
/// and a cold resume on a reopened store. The agent's own folder is `folder` at every step.
async fn lifecycle(rig: &Rig, id: &str, folder: &str) {
    let (run1, run2, run3) = (
        format!("run:{id}:1"),
        format!("run:{id}:2"),
        format!("run:{id}:3"),
    );

    // First turn: a new agent process starts in the folder and opens its session there.
    let mark = rig.mark();
    let engine = rig.open();
    let launched = accepted(&engine, rig.launch(id, "hi first", folder)).await;
    assert_eq!(launched["threadId"], id);
    let p = wait_run(&engine, id, &run1, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_all_in(&seen, folder, &format!("{id} first turn"));
    let starts = of_kind(&seen, "start");
    assert_eq!(starts.len(), 1, "{id}: one agent process: {seen:?}");
    assert_eq!(requests(&seen, "session/new").len(), 1, "{id}: {seen:?}");
    assert!(requests(&seen, "session/load").is_empty(), "{id}: {seen:?}");
    assert!(
        !prompts_with(&seen, "hi first").is_empty(),
        "{id}: the first prompt reached the agent: {seen:?}"
    );
    let first_pid = starts[0]["pid"].clone();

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
    assert!(
        requests(&seen, "session/new").is_empty() && requests(&seen, "session/load").is_empty(),
        "{id}: the warm turn opened a session: {seen:?}"
    );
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
    // The adapter opens its process session, then loads the saved conversation into it.
    assert_eq!(
        requests(&seen, "session/load").len(),
        1,
        "{id}: the saved conversation is loaded once: {seen:?}"
    );
    for load in requests(&seen, "session/load") {
        assert_eq!(
            load["sessionId"].as_str(),
            Some(format!("stub-session-{first_pid}").as_str()),
            "{id}: the cold start loads the saved conversation"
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
#[tokio::test(flavor = "current_thread")]
async fn two_plain_folders_each_run_the_real_agent_in_their_own_folder() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("two-plain");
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
#[tokio::test(flavor = "current_thread")]
async fn a_folder_nested_in_a_git_repository_runs_the_real_agent_there() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("nested-git");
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
#[tokio::test(flavor = "current_thread")]
async fn an_existing_worktree_runs_the_real_agent_in_that_worktree() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("worktree");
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
#[tokio::test(flavor = "current_thread")]
async fn a_missing_target_is_refused_and_starts_no_agent() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("missing");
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
#[tokio::test(flavor = "current_thread")]
async fn a_removed_folder_stops_warm_and_cold_turns_before_the_agent_starts() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("removed");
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
#[tokio::test(flavor = "current_thread")]
async fn a_shared_child_runs_its_own_real_agent_in_the_parent_folder() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("child");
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
            "modelSelection": {"instanceId": "grok", "model": "grok-build"},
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
