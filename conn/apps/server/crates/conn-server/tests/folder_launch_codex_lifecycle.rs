//! Launching a thread in an existing folder (Phase 2G-3), with the REAL engine and the REAL
//! Codex provider, over a controlled stand-in `codex app-server`. No Codex CLI, no network, no
//! account. Needs `node`; a test skips without it.
//!
//! Codex runs one shared `app-server` process that starts with no working folder. The bound
//! folder reaches it as the JSON-RPC `cwd` of `thread/start`, `thread/resume` and `turn/start`.
//! So the stand-in acts as a worker host, as Codex does for a turn: on every `turn/start` it
//! starts a worker process (`/bin/sh -c 'echo $$; pwd -P'`) with its current directory set to
//! the `cwd` it received, and logs the folder the worker reports and the worker's process id.
//! Each test compares the logged requests and the workers' own folders with the bound folder
//! byte for byte through the whole life of the thread: first turn, a launch retry, a warm
//! follow-up, a cold resume after a restart on a reopened store, a removed folder, and a
//! shared child on the same app-server.
//!
//! The Claude provider has no test here: its SDK host needs `node_modules`, which an offline
//! run cannot install.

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
use conn_provider_codex::{CodexConfig, CodexProvider};
use serde_json::{Value, json};

/// The text that keeps a stand-in turn open until Codex is told to interrupt it.
const HOLD: &str = "HOLD-THIS-TURN-OPEN";
/// The text of a shared child's task, so its turn is found in the log.
const CHILD_TASK: &str = "child-task-marker";

/// A stand-in `codex app-server`. Every log line holds the process id. A `turn/start` starts a
/// worker in the `cwd` it carries and logs the worker's own folder. A turn whose input holds
/// [`HOLD`] stays open until `turn/interrupt`. Each process numbers its own threads and turns.
const STAND_IN: &str = r#"#!/usr/bin/env node
const fs = require("node:fs");
const cp = require("node:child_process");
const LOG = __LOG__;
const log = (entry) => fs.appendFileSync(LOG, `${JSON.stringify({ pid: process.pid, ...entry })}\n`);
const write = (o) => process.stdout.write(`${JSON.stringify(o)}\n`);
const worker = (cwd) => {
  if (typeof cwd !== "string") return { cwd: null, error: "turn/start carried no cwd" };
  const r = cp.spawnSync("/bin/sh", ["-c", "echo $$; pwd -P"], { cwd, encoding: "utf8" });
  if (r.error || r.status !== 0) return { cwd: null, error: String(r.error ?? r.stderr) };
  const [workerPid, dir] = r.stdout.split("\n");
  return { cwd: dir, workerPid: Number(workerPid) };
};
const held = new Map();
let threads = 0;
let turns = 0;
log({ kind: "start", processCwd: process.cwd(), argv: process.argv.slice(2) });
require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (msg.method === undefined) return;
  const params = msg.params ?? {};
  const text = JSON.stringify(params.input ?? null);
  log({ kind: "request", method: msg.method, cwd: params.cwd ?? null, threadId: params.threadId ?? null,
        text: msg.method === "turn/start" ? text : null });
  if (msg.id === undefined) return;
  if (msg.method === "turn/start") {
    turns += 1;
    const turnId = `turn-${process.pid}-${turns}`;
    log({ kind: "worker", threadId: params.threadId ?? null, turnId, ...worker(params.cwd) });
    write({ id: msg.id, result: { turn: { id: turnId, status: "inProgress", items: [], startedAt: null } } });
    if (text.includes("__HOLD__")) { held.set(turnId, params.threadId); return; }
    write({ method: "item/completed", params: { threadId: params.threadId, turnId,
      item: { type: "agentMessage", id: `m-${process.pid}-${turns}`, text: "ok", phase: "final_answer" } } });
    write({ method: "turn/completed", params: { threadId: params.threadId,
      turn: { id: turnId, status: "completed", completedAt: 3 } } });
    return;
  }
  if (msg.method === "turn/interrupt") {
    write({ id: msg.id, result: {} });
    const threadId = held.get(params.turnId) ?? params.threadId;
    held.delete(params.turnId);
    log({ kind: "interrupt", turnId: params.turnId ?? null });
    write({ method: "turn/completed", params: { threadId,
      turn: { id: params.turnId, status: "interrupted", completedAt: 3 } } });
    return;
  }
  let result = {};
  if (msg.method === "initialize") result = { userAgent: "t3code_desktop/0.167.0 (x)" };
  else if (msg.method === "model/list") result = { data: [], nextCursor: null };
  else if (msg.method === "mcpServerStatus/list") result = { data: [] };
  else if (msg.method === "config/read") result = { config: {} };
  else if (msg.method === "thread/start") {
    threads += 1;
    result = { thread: { id: `thr-${process.pid}-${threads}`, createdAt: 1, updatedAt: 2 }, model: "m" };
  } else if (msg.method === "thread/resume")
    result = { thread: { id: params.threadId, createdAt: 1, updatedAt: 2 }, model: "m" };
  write({ id: msg.id, result });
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

/// One temp tree: a registered project (a git repository), a stand-in app-server and its log,
/// and the engine store. `open` makes a new engine and a new Codex provider on the same store,
/// so a second call is a server restart. Removed on drop.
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
            "conn-folder-engine-codex-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let root = git_repo(&base.join("project"));
        // The executable is named `codex`, a provider CLI name, so the spawn guard needs the
        // stand-in to sit under the temp folder, as it does.
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join("codex");
        let log = bin.join("codex.log");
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

    /// An engine with the folder-launch switch on, over the real Codex provider that starts the
    /// stand-in. The status probe is off, so no check runs a `codex`.
    fn open(&self) -> SqliteEngine {
        self.open_with_switch(true)
    }

    /// [`Rig::open`] with the folder-launch switch `on` or off, on the same store.
    fn open_with_switch(&self, on: bool) -> SqliteEngine {
        let provider: Arc<dyn Provider> = Arc::new(CodexProvider::new(
            "codex".into(),
            CodexConfig {
                binary: self.binary.clone(),
                home_path: Some(self.base.join("codex-home")),
                status_probe: false,
                model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
                ..CodexConfig::default()
            },
        ));
        let mut config = EngineConfig::new(self.base.join("engine.sqlite"));
        config.home = Some(self.base.join("home"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: self.root.to_string_lossy().into_owned(),
        }];
        config.providers = vec![provider];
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

    /// A launch of thread `id` (also its command id) into `folder`, as a client sends it.
    fn launch(&self, id: &str, text: &str, folder: &str) -> Value {
        json!({
            "commandId": id, "threadId": id, "projectId": self.project, "title": "Launched",
            "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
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

/// Waits until run `run` of `thread` ends, and returns its status and the projection.
async fn wait_ended(engine: &SqliteEngine, thread: &str, run: &str) -> (String, Value) {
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
                return (status.to_owned(), p);
            }
        }
        assert!(
            Instant::now() < deadline,
            "run {run} of {thread} never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until run `run` of `thread` ends, and checks it ended as `want`.
async fn wait_run(engine: &SqliteEngine, thread: &str, run: &str, want: &str) -> Value {
    let (status, p) = wait_ended(engine, thread, run).await;
    assert_eq!(status, want, "run {run} of {thread}: {p}");
    p
}

fn same(value: &Value, folder: &str) -> bool {
    value.as_str().map(str::as_bytes) == Some(folder.as_bytes())
}

fn of_kind<'a>(seen: &'a [Value], kind: &str) -> Vec<&'a Value> {
    seen.iter().filter(|e| e["kind"] == kind).collect()
}

fn requests<'a>(seen: &'a [Value], method: &str) -> Vec<&'a Value> {
    seen.iter()
        .filter(|e| e["kind"] == "request" && e["method"] == method)
        .collect()
}

/// The `turn/start` requests of `seen` whose input holds `text`.
fn turns_with<'a>(seen: &'a [Value], text: &str) -> Vec<&'a Value> {
    requests(seen, "turn/start")
        .into_iter()
        .filter(|e| e["text"].as_str().is_some_and(|t| t.contains(text)))
        .collect()
}

/// Every `cwd` Codex got in `seen` is `folder`; `thread/start`, `thread/resume` and
/// `turn/start` must carry one.
fn assert_wire_in(seen: &[Value], folder: &str, label: &str) {
    for entry in of_kind(seen, "request") {
        let must = ["thread/start", "thread/resume", "turn/start"]
            .iter()
            .any(|method| entry["method"] == *method);
        if must || !entry["cwd"].is_null() {
            assert!(
                same(&entry["cwd"], folder),
                "{label}: {} cwd is {}, not {folder}",
                entry["method"],
                entry["cwd"]
            );
        }
    }
}

/// The stand-in started `turns` workers in `seen`, one per `turn/start`, and each worker's own
/// folder (`pwd -P`) equals `folder` byte for byte. A worker is a process of its own, not the
/// app-server.
fn assert_workers(seen: &[Value], folder: &str, turns: usize, label: &str) {
    assert_eq!(
        requests(seen, "turn/start").len(),
        turns,
        "{label}: turn/start count: {seen:?}"
    );
    let workers = of_kind(seen, "worker");
    assert_eq!(
        workers.len(),
        turns,
        "{label}: one worker per turn: {seen:?}"
    );
    for worker in workers {
        assert!(
            worker["error"].is_null(),
            "{label}: the worker did not start in the folder: {worker}"
        );
        assert!(
            same(&worker["cwd"], folder),
            "{label}: the worker's own folder is {}, not {folder}",
            worker["cwd"]
        );
        assert!(
            worker["workerPid"].as_u64().is_some_and(|pid| pid > 0),
            "{label}: a worker process ran: {worker}"
        );
        assert_ne!(
            worker["workerPid"], worker["pid"],
            "{label}: the worker is not the app-server"
        );
    }
}

/// The stored thread is bound to exactly `folder`: no managed checkout, no branch.
fn assert_bound(p: &Value, folder: &str, project: &str) {
    assert_eq!(p["thread"]["folderPath"], json!(folder), "stored folder");
    assert!(p["thread"]["worktreePath"].is_null(), "no worktree path");
    assert!(p["thread"]["branch"].is_null(), "no branch");
    assert_eq!(p["thread"]["projectId"], json!(project), "launch project");
}

/// The whole life of one launch into `folder`: the first turn, a retry of the launch, a
/// follow-up on the warm session, and a cold resume on a reopened store. Codex gets `folder`
/// as the `cwd` of every thread and turn request, and every worker is in `folder`.
async fn lifecycle(rig: &Rig, id: &str, folder: &str) {
    let (run1, run2, run3) = (
        format!("run:{id}:1"),
        format!("run:{id}:2"),
        format!("run:{id}:3"),
    );

    // First turn: a new app-server starts, the thread starts in the folder, and the turn's
    // worker runs there.
    let mark = rig.mark();
    let engine = rig.open();
    let input = rig.launch(id, "hi first", folder);
    let launched = accepted(&engine, input.clone()).await;
    assert_eq!(launched["threadId"], id);
    let p = wait_run(&engine, id, &run1, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_wire_in(&seen, folder, &format!("{id} first turn"));
    assert_workers(&seen, folder, 1, &format!("{id} first turn"));
    let starts = of_kind(&seen, "start");
    assert_eq!(starts.len(), 1, "{id}: one app-server: {seen:?}");
    assert_eq!(requests(&seen, "thread/start").len(), 1, "{id}: {seen:?}");
    assert!(
        requests(&seen, "thread/resume").is_empty(),
        "{id}: {seen:?}"
    );
    assert_eq!(turns_with(&seen, "hi first").len(), 1, "{id}: {seen:?}");
    let first_pid = starts[0]["pid"].clone();

    // The same launch again (a client retry) replays: no second thread or run, and Codex sees
    // nothing: no process, no thread, no turn, no worker.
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
        of_kind(&seen, "start").is_empty() && of_kind(&seen, "worker").is_empty(),
        "{id}: the retry started a process: {seen:?}"
    );
    for method in ["thread/start", "thread/resume", "turn/start"] {
        assert!(
            requests(&seen, method).is_empty(),
            "{id}: the retry sent {method}: {seen:?}"
        );
    }

    // Follow-up on the same, warm session: no new app-server, no new or resumed thread, and a
    // new worker in the folder.
    let mark = rig.mark();
    dispatch(&engine, message(id, &format!("{id}:follow"), "again warm")).await;
    let p = wait_run(&engine, id, &run2, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_wire_in(&seen, folder, &format!("{id} warm turn"));
    assert_workers(&seen, folder, 1, &format!("{id} warm turn"));
    assert!(
        of_kind(&seen, "start").is_empty(),
        "{id}: the warm turn started an app-server: {seen:?}"
    );
    for method in ["thread/start", "thread/resume"] {
        assert!(
            requests(&seen, method).is_empty(),
            "{id}: the warm turn sent {method}: {seen:?}"
        );
    }
    assert_eq!(turns_with(&seen, "again warm").len(), 1, "{id}: {seen:?}");
    engine.shutdown().await;
    drop(engine);

    // A restart on the same store: a new provider and a new app-server resume the saved thread
    // in the folder, and the new turn's worker runs there.
    let mark = rig.mark();
    let engine = rig.open();
    dispatch(&engine, message(id, &format!("{id}:cold"), "after restart")).await;
    let p = wait_run(&engine, id, &run3, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_wire_in(&seen, folder, &format!("{id} cold resume"));
    assert_workers(&seen, folder, 1, &format!("{id} cold resume"));
    let starts = of_kind(&seen, "start");
    assert_eq!(starts.len(), 1, "{id}: a new app-server: {seen:?}");
    assert_ne!(starts[0]["pid"], first_pid, "{id}: not the first process");
    assert!(
        requests(&seen, "thread/start").is_empty(),
        "{id}: the cold start made a new thread: {seen:?}"
    );
    let resumes = requests(&seen, "thread/resume");
    assert_eq!(resumes.len(), 1, "{id}: one thread/resume: {seen:?}");
    assert_eq!(
        resumes[0]["threadId"].as_str(),
        Some(format!("thr-{first_pid}-1").as_str()),
        "{id}: the cold start resumes the saved thread"
    );
    assert_eq!(
        turns_with(&seen, "after restart").len(),
        1,
        "{id}: {seen:?}"
    );
    assert!(
        of_kind(&seen, "worker")
            .iter()
            .all(|w| w["pid"] == starts[0]["pid"]),
        "{id}: the worker came from the new app-server: {seen:?}"
    );
    assert_bound(&projection(&engine, id).await, folder, &rig.project);
    engine.shutdown().await;
    drop(engine);
}

/// A plain folder, then a second plain folder, on one store: each thread's Codex requests and
/// workers are in its own folder through every phase, and the project root gains nothing.
#[tokio::test(flavor = "current_thread")]
async fn codex_two_plain_folders_run_the_worker_in_their_own_folder() {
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

/// A folder nested inside a Git repository: the worker runs in the nested folder, not in the
/// repository root, and the repository gains no worktree.
#[tokio::test(flavor = "current_thread")]
async fn codex_a_folder_nested_in_a_git_repository_runs_the_worker_there() {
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

/// An existing `git worktree add` worktree of the project binds as a folder: the worker runs in
/// the worktree, the thread stores `folderPath` and no `worktreePath`, and no worktree is made.
#[tokio::test(flavor = "current_thread")]
async fn codex_an_existing_worktree_runs_the_worker_in_that_worktree() {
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
/// app-server is never started (the log gains nothing), before and after a valid launch.
#[tokio::test(flavor = "current_thread")]
async fn codex_a_missing_target_is_refused_and_starts_no_worker() {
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
        "no app-server started: {:?}",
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
    assert_workers(&rig.entries(), &ok, 1, "valid launch");
    let log = rig.entries();
    let threads = shell_threads(&engine).await;
    assert_eq!(threads.as_array().unwrap().len(), 1);
    let text = refusal(&engine, rig.launch("r-2", "hi", &missing)).await;
    assert!(text.contains("does not exist"), "{text}");
    assert_eq!(
        rig.entries(),
        log,
        "a refused launch wrote to the app-server log"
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
/// restart. The saved binding stays, Codex logs nothing new (no app-server, no thread, no turn,
/// no worker) and the folder is not made again.
#[tokio::test(flavor = "current_thread")]
async fn codex_a_removed_folder_stops_warm_and_cold_turns_before_any_worker_starts() {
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
    assert_wire_in(&rig.entries(), &folder, "first turn");
    assert_workers(&rig.entries(), &folder, 1, "first turn");

    // Warm: the session is open, then the folder is gone.
    std::fs::remove_dir_all(&folder).unwrap();
    let mark = rig.mark();
    dispatch(&engine, message("l1", "l1:warm", "again warm")).await;
    let p = wait_run(&engine, "l1", "run:l1:2", "failed").await;
    assert_bound(&p, &folder, &rig.project);
    assert!(
        rig.since(mark).is_empty(),
        "the warm turn reached Codex: {:?}",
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
        "the cold turn started Codex: {:?}",
        rig.since(mark)
    );
    assert!(!Path::new(&folder).exists(), "the folder was made again");
    assert_eq!(shell_threads(&engine).await[0]["folderPath"], json!(folder));
    engine.shutdown().await;
}

/// A shared child of a running bound thread inherits the folder: on the same shared app-server
/// (no second process) it starts its own thread in the folder, and the worker of its turn runs
/// there. The parent stays open on a held turn until the test interrupts it.
#[tokio::test(flavor = "current_thread")]
async fn codex_a_shared_child_runs_its_worker_in_the_parent_folder() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("child");
    let folder = rig.dir("work");
    let engine = rig.open();
    accepted(&engine, rig.launch("t1", HOLD, &folder)).await;

    // The parent's turn is on the wire, its worker is in the folder, and its run is running.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let running = projection(&engine, "t1").await["runs"][0]["status"] == "running";
        let seen = rig.entries();
        if running && !turns_with(&seen, HOLD).is_empty() && !of_kind(&seen, "worker").is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "the parent's turn never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let parent = rig.entries();
    assert_wire_in(&parent, &folder, "parent");
    assert_workers(&parent, &folder, 1, "parent");
    let app_server = of_kind(&parent, "start");
    assert_eq!(app_server.len(), 1, "one app-server: {parent:?}");
    let app_server_pid = app_server[0]["pid"].clone();

    let mark = rig.mark();
    dispatch(
        &engine,
        json!({
            "type": "delegated_task.request", "commandId": "d1", "parentThreadId": "t1",
            "parentRunId": "run:t1:1", "parentNodeId": "node:run:t1:1:root", "task": CHILD_TASK,
            "title": "Helper",
            "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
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
    assert_wire_in(&seen, &folder, "shared child");
    assert_workers(&seen, &folder, 1, "shared child");
    assert!(
        of_kind(&seen, "start").is_empty(),
        "the child shares the parent's app-server: {seen:?}"
    );
    assert!(
        seen.iter().all(|e| e["pid"] == app_server_pid),
        "every line came from the one app-server: {seen:?}"
    );
    assert_eq!(
        requests(&seen, "thread/start").len(),
        1,
        "the child started its own thread: {seen:?}"
    );
    assert_eq!(turns_with(&seen, CHILD_TASK).len(), 1, "{seen:?}");
    // The parent is still open: only its own turn is held.
    assert_eq!(
        projection(&engine, "t1").await["runs"][0]["status"],
        "running"
    );

    // Stop the parent: Codex gets `turn/interrupt` and ends the held turn.
    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop-1", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    let (status, _) = wait_ended(&engine, "t1", "run:t1:1").await;
    assert!(
        ["interrupted", "cancelled"].contains(&status.as_str()),
        "the parent's run ended as {status}"
    );
    assert!(
        !of_kind(&rig.entries(), "interrupt").is_empty(),
        "Codex was told to interrupt the held turn"
    );
    engine.shutdown().await;
}

/// The `thread.create` of batch child `index` of parent `p1`, as `create_threads` builds it
/// (`conn-mcp/src/tools/create_threads.rs`): the parent's project, no branch and no worktree
/// path, created by an agent through MCP, with a first message that names the sending thread.
fn batch_child(parent: &Value, index: usize, prompt: &str) -> Value {
    json!({
        "type": "thread.create", "commandId": format!("batch:{index}"),
        "threadId": format!("thread:mcp:batch:{index}"),
        "projectId": parent["thread"]["projectId"], "title": format!("Batch {index}"),
        "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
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

/// A bound parent `p1` whose first turn completed: the engine (switch on) and the parent's
/// projection.
async fn finished_parent(rig: &Rig, folder: &str) -> (SqliteEngine, Value) {
    let engine = rig.open();
    accepted(&engine, rig.launch("p1", "hi parent", folder)).await;
    let p = wait_run(&engine, "p1", "run:p1:1", "completed").await;
    assert_bound(&p, folder, &rig.project);
    assert_wire_in(&rig.entries(), folder, "parent");
    assert_workers(&rig.entries(), folder, 1, "parent");
    (engine, p)
}

/// Two batch children of a bound parent start in the parent's folder: on the parent's shared
/// app-server each starts its own thread in the folder, and the worker of each turn runs
/// there, byte for byte.
#[tokio::test(flavor = "current_thread")]
async fn codex_two_batch_children_run_their_workers_in_the_parent_folder() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("batch");
    let folder = rig.dir("work");
    let (engine, parent) = finished_parent(&rig, &folder).await;
    let entries = rig.entries();
    let app_server = of_kind(&entries, "start");
    assert_eq!(app_server.len(), 1, "one app-server");
    let app_server_pid = app_server[0]["pid"].clone();

    let mark = rig.mark();
    let markers = ["batch-marker-a", "batch-marker-b"];
    for (index, marker) in markers.iter().enumerate() {
        let command = batch_child(&parent, index, marker);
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
    assert_wire_in(&seen, &folder, "batch children");
    assert_workers(&seen, &folder, 2, "batch children");
    assert!(
        of_kind(&seen, "start").is_empty(),
        "the children share the parent's app-server: {seen:?}"
    );
    assert!(
        seen.iter().all(|e| e["pid"] == app_server_pid),
        "every line came from the one app-server: {seen:?}"
    );
    assert_eq!(
        requests(&seen, "thread/start").len(),
        2,
        "each child started its own thread: {seen:?}"
    );
    assert!(requests(&seen, "thread/resume").is_empty(), "{seen:?}");
    for marker in markers {
        assert_eq!(
            turns_with(&seen, marker).len(),
            1,
            "the task {marker} ran in one turn: {seen:?}"
        );
    }
    assert_eq!(shell_threads(&engine).await.as_array().unwrap().len(), 3);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    engine.shutdown().await;
}

/// With the switch off, a batch child of a bound parent is refused: no thread, no run, no
/// app-server, no thread request and no worker. The parent's saved binding stays.
#[tokio::test(flavor = "current_thread")]
async fn codex_a_batch_child_with_the_switch_off_is_refused_and_starts_no_worker() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("batch-off");
    let folder = rig.dir("work");
    let (engine, parent) = finished_parent(&rig, &folder).await;
    engine.shutdown().await;
    drop(engine);

    let mark = rig.mark();
    let engine = rig.open_with_switch(false);
    let threads = shell_threads(&engine).await;
    assert_eq!(threads.as_array().unwrap().len(), 1);
    for index in 0..2 {
        let command = batch_child(&parent, index, "batch-marker-off");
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
        "a refused child reached Codex: {:?}",
        rig.since(mark)
    );
    assert_bound(&projection(&engine, "p1").await, &folder, &rig.project);
    engine.shutdown().await;
}

/// After the parent's folder is replaced by a symlink to another folder, a batch child is
/// refused (the engine binds the exact folder, never the one a link resolves to): no thread, no
/// run, no thread request and no worker, and nothing is written to either folder.
#[tokio::test(flavor = "current_thread")]
async fn codex_a_batch_child_after_the_folder_became_a_symlink_is_refused() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let rig = Rig::new("batch-link");
    let folder = rig.dir("work");
    let elsewhere = rig.dir("elsewhere");
    let (engine, parent) = finished_parent(&rig, &folder).await;

    std::fs::remove_dir_all(&folder).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
    let threads = shell_threads(&engine).await;
    assert_eq!(threads.as_array().unwrap().len(), 1);
    let mark = rig.mark();
    for index in 0..2 {
        let command = batch_child(&parent, index, "batch-marker-link");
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
        "a refused child reached Codex: {:?}",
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
