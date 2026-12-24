//! Launching a thread in an existing folder (Phase 2G-3), with the REAL engine, the REAL Claude
//! provider and the REAL SDK host, over a stub `claude` CLI. No model, no network, no account.
//! Needs `node` and the installed SDK host (`helpers/sdk-host/node_modules`); a test skips
//! without them.
//!
//! `Engine::launch_thread` with `{"type": "existing_folder", ...}` and `message.dispatch` drive
//! `ClaudeProvider`, which starts the SDK host (`node helpers/sdk-host/index.mjs`). The host
//! runs each CLI through `/bin/sh -c GROUP_WATCH_SCRIPT ... <cwd> <command>`, and that shell
//! does `cd -P` into the session folder. The stub CLI logs its own `process.cwd()` on every
//! line: at start (with its argv), for each user message, and for a worker it starts for that
//! message (`/bin/sh -c 'pwd -P'`). Each test compares the logged folders with the bound
//! folder byte for byte through the whole life of the thread: first turn, a launch retry, a
//! warm follow-up, cold resume on a reopened store, a removed folder, a shared child and a
//! batch child.
//!
//! The stub speaks the CLI's stream-json protocol by replaying the recorded turn
//! `conn-provider-claude/testdata/cli/e01_turn.ndjson`, and writes the transcript a cold
//! resume looks for. It is written into the test's temp folder at run time. Provider-level
//! proof of the same cwd, without the engine, is in `conn-provider-claude/src/folder_cwd.rs`.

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
use conn_provider_claude::{ClaudeConfig, ClaudeProvider, HelperCommand};
use serde_json::{Value, json};

/// The text that keeps a stub turn open until the stub gets an `interrupt`.
const HOLD: &str = "HOLD-THIS-TURN-OPEN";
/// The text of a shared child's task, so its prompt is found in the log.
const CHILD_TASK: &str = "child-task-marker";
/// The text of a batch child's first message.
const BATCH_TASK: &str = "batch-task-marker";

/// A stub `claude` CLI. Every log line holds the process id and the process folder
/// (`process.cwd()`). A turn whose text holds [`HOLD`] stops after the session's `init` and
/// stays open until an `interrupt` request. The stub exits when its stdin closes.
const STUB: &str = r#"#!__NODE__
const fs = require("node:fs");
const path = require("node:path");
const cp = require("node:child_process");
const { randomUUID } = require("node:crypto");
const LOG = __LOG__;
const TURN = __TURN__;
const HOLD = "__HOLD__";
const argv = process.argv.slice(2);
const flag = (name) => {
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === name) return argv[i + 1];
    if (argv[i].startsWith(`${name}=`)) return argv[i].slice(name.length + 1);
  }
  return undefined;
};
const sessionId = flag("--session-id") ?? flag("--resume") ?? `stub-${process.pid}`;
const log = (entry) =>
  fs.appendFileSync(LOG, `${JSON.stringify({ pid: process.pid, processCwd: process.cwd(), ...entry })}\n`);
const write = (line) => process.stdout.write(`${line}\n`);
const configDir = process.env.CLAUDE_CONFIG_DIR ?? path.join(process.env.HOME ?? "/", ".claude");
log({ kind: "start", argv, sessionId, resume: flag("--resume") ?? null, configDir });

// One recorded turn: what the CLI wrote after the first user message.
const recorded = fs.readFileSync(TURN, "utf8").split("\n").filter(Boolean).map((l) => JSON.parse(l));
const firstUser = recorded.findIndex((r) => r.dir === "out" && r.msg.type === "user");
const turnLines = recorded.slice(firstUser + 1).filter((r) => r.dir === "in").map((r) => r.msg);
const recordedSession = turnLines.find((m) => typeof m.session_id === "string" && m.session_id !== "")?.session_id;
const recordedCwd = turnLines.find((m) => m.type === "system" && m.subtype === "init")?.cwd;

// The recorded turn for this process: its session id and folder, and fresh message and event
// ids, so a second turn never repeats the first one's ids. Whole JSON strings only.
const replay = () => {
  const map = new Map([[recordedSession, sessionId], [recordedCwd, process.cwd()]]);
  const collect = (value) => {
    if (Array.isArray(value)) return value.forEach(collect);
    if (value === null || typeof value !== "object") return undefined;
    for (const [key, item] of Object.entries(value)) {
      const isId = key === "uuid" || key === "api_message_id" || (key === "id" && String(item).startsWith("msg_"));
      if (typeof item === "string" && isId) {
        if (!map.has(item)) map.set(item, key === "uuid" ? randomUUID() : `msg_${randomUUID().replaceAll("-", "")}`);
      } else collect(item);
    }
    return undefined;
  };
  turnLines.forEach(collect);
  return turnLines.map((m) => {
    let text = JSON.stringify(m);
    for (const [from, to] of map) text = text.split(JSON.stringify(from)).join(JSON.stringify(to));
    return text;
  });
};

// A transcript the adapter can find on a cold resume: `<config>/projects/<slug>/<id>.jsonl`.
const transcriptDir = path.join(configDir, "projects", process.cwd().replace(/[^a-zA-Z0-9]/g, "-"));
let lastUuid = null;
const transcript = (type, uuid, message) => {
  fs.mkdirSync(transcriptDir, { recursive: true });
  const row = { type, uuid, parentUuid: lastUuid, sessionId, cwd: process.cwd(),
    timestamp: new Date(0).toISOString(), isSidechain: false, userType: "external", version: "2.1.322", message };
  fs.appendFileSync(path.join(transcriptDir, `${sessionId}.jsonl`), `${JSON.stringify(row)}\n`);
  lastUuid = uuid;
};

const canned = (request) => {
  switch (request?.subtype) {
    case "mcp_set_servers":
      return { added: Object.keys(request.servers ?? {}), removed: [], errors: {} };
    case "initialize":
      return { commands: [], agents: [], output_style: "default", available_output_styles: [], models: [],
        account: {}, current_permission_mode: "default", claude_code_version: "2.1.322" };
    default:
      return {};
  }
};
const answer = (msg) =>
  write(JSON.stringify({ type: "control_response", response: { subtype: "success", request_id: msg.request_id,
    response: canned(msg.request), pending_permission_requests: [], pending_user_dialog_requests: [] } }));

const textOf = (msg) => {
  const content = msg.message?.content;
  if (typeof content === "string") return content;
  return (Array.isArray(content) ? content : []).map((b) => b?.text ?? "").join("\n");
};

let turns = 0;
let held = null;
const onUser = (msg) => {
  turns += 1;
  const text = textOf(msg);
  log({ kind: "user", turn: turns, text });
  // A worker the CLI starts: it inherits the CLI's folder.
  const r = cp.spawnSync("/bin/sh", ["-c", "echo $$; pwd -P"], { encoding: "utf8" });
  const [workerPid, workerCwd] = (r.stdout ?? "").split("\n");
  const ok = r.status === 0;
  log({ kind: "worker", turn: turns, cwd: ok ? workerCwd : null, workerPid: Number(workerPid),
    error: ok ? null : String(r.error ?? r.stderr) });
  transcript("user", randomUUID(), msg.message);
  const lines = replay();
  const parsed = lines.map((l) => JSON.parse(l));
  const assistant = parsed.find((m) => m.type === "assistant" && m.parent_tool_use_id == null);
  if (assistant) transcript("assistant", assistant.uuid, assistant.message);
  if (text.includes(HOLD)) {
    const cut = parsed.findIndex((m) => m.type === "stream_event");
    lines.slice(0, cut).forEach(write);
    held = lines.slice(cut);
    return;
  }
  lines.forEach(write);
};

require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (msg.type === "control_request") {
    answer(msg);
    if (msg.request?.subtype === "interrupt" && held !== null) {
      held.forEach(write);
      held = null;
    }
    return;
  }
  if (msg.type === "user") onUser(msg);
});
process.stdin.on("end", () => process.exit(0));
process.on("SIGTERM", () => process.exit(143));
"#;

/// The absolute path of `node`, from node itself; `None` when it does not run.
fn node_path() -> Option<PathBuf> {
    let out = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let path = PathBuf::from(text.trim());
    (out.status.success() && path.is_absolute()).then_some(path)
}

/// What the tests need, or why they skip.
struct Tools {
    node: PathBuf,
    /// The SDK host's script, with its `node_modules` installed.
    host: PathBuf,
    /// The recorded turn the stub replays.
    turn: PathBuf,
}

fn tools() -> Option<Tools> {
    let Some(node) = node_path() else {
        eprintln!("skipped: no node");
        return None;
    };
    let server = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let host_dir = server.join("helpers/sdk-host");
    let host = host_dir.join("index.mjs");
    if !host.is_file()
        || !host_dir
            .join("node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs")
            .is_file()
    {
        eprintln!("skipped: the SDK host is not installed (npm ci in helpers/sdk-host)");
        return None;
    }
    let turn = server.join("crates/conn-provider-claude/testdata/cli/e01_turn.ndjson");
    assert!(turn.is_file(), "the recorded turn exists: {turn:?}");
    Some(Tools { node, host, turn })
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

/// One temp tree: a registered project (a git repository), a stub CLI and its log, a Claude
/// home and the engine store. `open` makes a new engine, a new Claude provider and so a new
/// SDK host on the same store, so a second call is a server restart. Removed on drop.
struct Rig {
    host: PathBuf,
    base: PathBuf,
    root: PathBuf,
    binary: PathBuf,
    log: PathBuf,
    project: String,
}

impl Rig {
    fn new(tools: &Tools, name: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "conn-folder-engine-claude-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        let root = git_repo(&base.join("project"));
        // The executable is named `claude`, a provider CLI name. The SDK host starts it, not
        // this test binary, and the stub sits under the temp folder as the spawn guard wants.
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let binary = bin.join("claude");
        let log = bin.join("claude.log");
        let script = STUB
            .replace("__NODE__", &tools.node.to_string_lossy())
            .replace("__LOG__", &serde_json::to_string(&log).unwrap())
            .replace("__TURN__", &serde_json::to_string(&tools.turn).unwrap())
            .replace("__HOLD__", HOLD);
        conn_support::test_util::executable(&binary, &script).unwrap();
        Self {
            project: SqliteEngine::project_id_for(&root.to_string_lossy()),
            host: tools.host.clone(),
            base,
            root,
            binary,
            log,
        }
    }

    /// The real Claude provider over the real SDK host and the stub. The Claude home does not
    /// exist yet (the stub writes its transcripts there), so no real `~/.claude` is read. The
    /// status probe is off, so no check runs a `claude`.
    fn provider(&self) -> Arc<dyn Provider> {
        Arc::new(ClaudeProvider::new(
            "claudeAgent".into(),
            ClaudeConfig {
                binary: self.binary.clone(),
                home_path: Some(self.base.join("claude-home")),
                helper: HelperCommand::from_path(self.host.clone()),
                status_probe: false,
                model_manifest: conn_provider::testing::hub_catalog("claude", "claude-haiku-5-5"),
                ..ClaudeConfig::default()
            },
        ))
    }

    /// An engine with the folder-launch switch on, over the real provider.
    fn open(&self) -> SqliteEngine {
        let mut config = EngineConfig::new(self.base.join("engine.sqlite"));
        config.home = Some(self.base.join("home"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: self.root.to_string_lossy().into_owned(),
        }];
        config.providers = vec![self.provider()];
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

    /// The model selection of the rig's provider.
    fn selection(&self) -> Value {
        json!({"instanceId": "claudeAgent", "model": "claude-haiku-5-5"})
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

    /// The `thread.create` command of a batch child, as `create_threads` builds it for a bound
    /// parent: no branch, no worktree, and the first message in `initialMessage`.
    fn batch_create(&self, id: &str, parent: &str, text: &str) -> Value {
        json!({
            "type": "thread.create", "commandId": id, "threadId": id,
            "projectId": self.project, "title": "Batch child",
            "modelSelection": self.selection(),
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null,
            "createdBy": "agent", "creationSource": "mcp",
            "initialMessage": {"senderThreadId": parent, "messageId": format!("message:{id}"),
                "text": text, "attachments": []},
        })
    }

    /// The stub's log lines so far.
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

/// A batch child's `thread.create` in `folder`: `Ok` when the engine took it, else the
/// refusal as JSON text.
async fn create_in_folder(
    engine: &SqliteEngine,
    command: Value,
    folder: &str,
) -> Result<(), String> {
    match engine
        .create_thread_in_folder(from_json(command).unwrap(), folder.to_owned())
        .await
    {
        Ok(_) => Ok(()),
        Err(EngineError::Rejected(e)) => Err(to_json(&e).to_string()),
        Err(EngineError::Internal(e)) => panic!("internal: {e}"),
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
    let deadline = Instant::now() + Duration::from_secs(60);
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

/// Every log line of `seen` has the CLI's process folder `folder`, and every worker's own
/// folder is `folder`. The lines must not be empty.
fn assert_all_in(seen: &[Value], folder: &str, label: &str) {
    assert!(!seen.is_empty(), "{label}: the CLI logged nothing");
    for entry in seen {
        assert!(
            same(&entry["processCwd"], folder),
            "{label}: the CLI's process folder is {}, not {folder}: {entry}",
            entry["processCwd"]
        );
        if entry["kind"] == "worker" {
            assert!(
                same(&entry["cwd"], folder),
                "{label}: the worker's folder is {}, not {folder}: {entry}",
                entry["cwd"]
            );
        }
    }
}

fn of_kind<'a>(seen: &'a [Value], kind: &str) -> Vec<&'a Value> {
    seen.iter().filter(|e| e["kind"] == kind).collect()
}

/// The user prompts of `seen` that hold `text`.
fn prompts_with<'a>(seen: &'a [Value], text: &str) -> Vec<&'a Value> {
    of_kind(seen, "user")
        .into_iter()
        .filter(|e| e["text"].as_str().is_some_and(|t| t.contains(text)))
        .collect()
}

/// The value of `flag` in a logged argv: the SDK writes `--flag=value`; `--flag value` counts
/// too.
fn flag_value(start: &Value, flag: &str) -> Option<String> {
    let argv: Vec<&str> = start["argv"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let prefix = format!("{flag}=");
    argv.iter().enumerate().find_map(|(at, arg)| {
        if let Some(value) = arg.strip_prefix(&prefix) {
            Some(value.to_owned())
        } else if *arg == flag {
            argv.get(at + 1).map(|v| (*v).to_owned())
        } else {
            None
        }
    })
}

/// The stored thread is bound to exactly `folder`: no managed checkout, no branch.
fn assert_bound(p: &Value, folder: &str, project: &str) {
    assert_eq!(p["thread"]["folderPath"], json!(folder), "stored folder");
    assert!(p["thread"]["worktreePath"].is_null(), "no worktree path");
    assert!(p["thread"]["branch"].is_null(), "no branch");
    assert_eq!(p["thread"]["projectId"], json!(project), "launch project");
}

/// The whole life of one launch into `folder`: the first turn, a retry of the launch, a
/// follow-up on the warm CLI, and a cold resume on a reopened store. The CLI's own folder, and
/// its worker's, is `folder` at every step.
async fn lifecycle(rig: &Rig, id: &str, folder: &str) {
    let (run1, run2, run3) = (
        format!("run:{id}:1"),
        format!("run:{id}:2"),
        format!("run:{id}:3"),
    );

    // First turn: a new CLI process starts in the folder and gets the prompt there.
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
    assert_eq!(starts.len(), 1, "{id}: one CLI process: {seen:?}");
    let native = flag_value(starts[0], "--session-id")
        .unwrap_or_else(|| panic!("{id}: a new conversation: {}", starts[0]));
    assert!(
        flag_value(starts[0], "--resume").is_none(),
        "{id}: a first start does not resume: {}",
        starts[0]
    );
    assert_eq!(
        prompts_with(&seen, "hi first").len(),
        1,
        "{id}: the first prompt reached the CLI once: {seen:?}"
    );
    assert_eq!(of_kind(&seen, "worker").len(), 1, "{id}: {seen:?}");
    let first_pid = starts[0]["pid"].clone();

    // The same launch again (a client retry) replays: no second thread or run, and the CLI
    // sees nothing: no process, no prompt, no worker.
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
    assert!(
        rig.since(mark).is_empty(),
        "{id}: the retry reached the CLI: {:?}",
        rig.since(mark)
    );

    // Follow-up on the same, warm CLI: no new process, still in the folder.
    let mark = rig.mark();
    dispatch(&engine, message(id, &format!("{id}:follow"), "again warm")).await;
    let p = wait_run(&engine, id, &run2, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_all_in(&seen, folder, &format!("{id} warm turn"));
    assert!(
        of_kind(&seen, "start").is_empty(),
        "{id}: the warm turn started a CLI process: {seen:?}"
    );
    assert_eq!(
        prompts_with(&seen, "again warm").len(),
        1,
        "{id}: the warm prompt reached the CLI once: {seen:?}"
    );
    assert_eq!(of_kind(&seen, "worker").len(), 1, "{id}: {seen:?}");
    engine.shutdown().await;
    drop(engine);

    // A restart on the same store: a new provider, a new SDK host and a new CLI process
    // resume the saved conversation in the folder.
    let mark = rig.mark();
    let engine = rig.open();
    dispatch(&engine, message(id, &format!("{id}:cold"), "after restart")).await;
    let p = wait_run(&engine, id, &run3, "completed").await;
    assert_bound(&p, folder, &rig.project);
    let seen = rig.since(mark);
    assert_all_in(&seen, folder, &format!("{id} cold resume"));
    let starts = of_kind(&seen, "start");
    assert_eq!(starts.len(), 1, "{id}: a new CLI process: {seen:?}");
    assert_ne!(starts[0]["pid"], first_pid, "{id}: not the first process");
    assert_eq!(
        flag_value(starts[0], "--resume").as_deref(),
        Some(native.as_str()),
        "{id}: the cold start resumes the saved conversation: {}",
        starts[0]
    );
    assert!(
        flag_value(starts[0], "--session-id").is_none(),
        "{id}: the cold start made a new conversation: {}",
        starts[0]
    );
    assert_eq!(
        prompts_with(&seen, "after restart").len(),
        1,
        "{id}: the cold prompt reached the CLI once: {seen:?}"
    );
    assert_eq!(of_kind(&seen, "worker").len(), 1, "{id}: {seen:?}");
    assert_bound(&projection(&engine, id).await, folder, &rig.project);
    engine.shutdown().await;
    drop(engine);
}

/// A plain folder, then a second plain folder, on one store: each thread's CLI runs in its own
/// folder through every phase, and the project root gains nothing.
#[tokio::test(flavor = "current_thread")]
async fn two_plain_folders_each_run_the_real_claude_cli_in_their_own_folder() {
    let Some(tools) = tools() else { return };
    let rig = Rig::new(&tools, "two-plain");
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

/// A folder nested inside a Git repository: the CLI runs in the nested folder, not in the
/// repository root, and the repository gains no worktree.
#[tokio::test(flavor = "current_thread")]
async fn a_folder_nested_in_a_git_repository_runs_the_real_claude_cli_there() {
    let Some(tools) = tools() else { return };
    let rig = Rig::new(&tools, "nested-git");
    let outer = git_repo(Path::new(&rig.dir("outer")));
    let nested = rig.dir("outer/sub/inner");
    assert_ne!(nested, outer.to_str().unwrap());
    let before = git_in(&outer, &["worktree", "list", "--porcelain"]);
    lifecycle(&rig, "l-nested", &nested).await;
    assert_eq!(git_in(&outer, &["worktree", "list", "--porcelain"]), before);
    assert!(!outer.join(".git/worktrees").exists());
}

/// An existing `git worktree add` worktree of the project binds as a folder: the CLI runs in
/// the worktree, the thread stores `folderPath` and no `worktreePath`, and no worktree is made.
#[tokio::test(flavor = "current_thread")]
async fn an_existing_worktree_runs_the_real_claude_cli_in_that_worktree() {
    let Some(tools) = tools() else { return };
    let rig = Rig::new(&tools, "worktree");
    let linked = worktree_add(&rig.root, &rig.base.join("project-linked"));
    let before = git_in(&rig.root, &["worktree", "list", "--porcelain"]);
    lifecycle(&rig, "l-linked", linked.to_str().unwrap()).await;
    assert_eq!(
        git_in(&rig.root, &["worktree", "list", "--porcelain"]),
        before
    );
}

/// A missing target is refused before anything starts: no thread, no run, no folder, and the
/// CLI is never started (the log gains nothing), before and after a valid launch.
#[tokio::test(flavor = "current_thread")]
async fn a_missing_target_is_refused_and_starts_no_claude_cli() {
    let Some(tools) = tools() else { return };
    let rig = Rig::new(&tools, "missing");
    let missing = rig.path("not/there/yet");
    let engine = rig.open();

    let text = refusal(&engine, rig.launch("r-1", "hi", &missing)).await;
    assert!(text.contains("does not exist"), "{text}");
    assert!(
        rig.entries().is_empty(),
        "no CLI process started: {:?}",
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
    assert_all_in(&rig.entries(), &ok, "the valid launch");
    let log = rig.entries();
    let threads = shell_threads(&engine).await;
    assert_eq!(threads.as_array().unwrap().len(), 1);
    let text = refusal(&engine, rig.launch("r-2", "hi", &missing)).await;
    assert!(text.contains("does not exist"), "{text}");
    assert_eq!(rig.entries(), log, "a refused launch wrote to the CLI log");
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
/// restart. The saved binding stays, the CLI logs nothing new (no process, no prompt) and the
/// folder is not made again.
#[tokio::test(flavor = "current_thread")]
async fn a_removed_folder_stops_warm_and_cold_turns_before_the_claude_cli_starts() {
    let Some(tools) = tools() else { return };
    let rig = Rig::new(&tools, "removed");
    let folder = rig.dir("work");
    let engine = rig.open();
    accepted(&engine, rig.launch("l1", "hi", &folder)).await;
    let p = wait_run(&engine, "l1", "run:l1:1", "completed").await;
    assert_bound(&p, &folder, &rig.project);
    assert_all_in(&rig.entries(), &folder, "first turn");

    // Warm: the CLI is open, then the folder is gone.
    std::fs::remove_dir_all(&folder).unwrap();
    let mark = rig.mark();
    dispatch(&engine, message("l1", "l1:warm", "again warm")).await;
    let p = wait_run(&engine, "l1", "run:l1:2", "failed").await;
    assert_bound(&p, &folder, &rig.project);
    assert!(
        rig.since(mark).is_empty(),
        "the warm turn reached the CLI: {:?}",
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
        "the cold turn started a CLI: {:?}",
        rig.since(mark)
    );
    assert!(!Path::new(&folder).exists(), "the folder was made again");
    assert_eq!(shell_threads(&engine).await[0]["folderPath"], json!(folder));
    engine.shutdown().await;
}

/// A shared child of a running bound thread inherits the folder: its own CLI process starts
/// there and gets the child's task there. The parent stays open on a held turn (the stub holds
/// a turn that holds the marker until it gets an `interrupt`).
#[tokio::test(flavor = "current_thread")]
async fn a_shared_child_runs_its_own_claude_cli_in_the_parent_folder() {
    let Some(tools) = tools() else { return };
    let rig = Rig::new(&tools, "child");
    let folder = rig.dir("work");
    let engine = rig.open();
    accepted(&engine, rig.launch("t1", HOLD, &folder)).await;

    // The parent's prompt is at the CLI and its run is running.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let running = projection(&engine, "t1").await["runs"][0]["status"] == "running";
        if running && !prompts_with(&rig.entries(), HOLD).is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "the parent's turn never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_all_in(&rig.entries(), &folder, "parent");
    let parent_native = flag_value(of_kind(&rig.entries(), "start")[0], "--session-id");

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
    let starts = of_kind(&seen, "start");
    assert_eq!(
        starts.len(),
        1,
        "the child has its own CLI process: {seen:?}"
    );
    let child_native = flag_value(starts[0], "--session-id");
    assert!(child_native.is_some(), "a new conversation: {}", starts[0]);
    assert_ne!(child_native, parent_native, "not the parent's conversation");
    assert_eq!(
        prompts_with(&seen, CHILD_TASK).len(),
        1,
        "the child's task reached its CLI once: {seen:?}"
    );
    // The held parent may still log its own worker late: count the child's process only.
    let child_pid = &starts[0]["pid"];
    let child_workers = of_kind(&seen, "worker")
        .into_iter()
        .filter(|w| &w["pid"] == child_pid)
        .count();
    assert_eq!(child_workers, 1, "{seen:?}");
    // The parent is still open: only its own turn is held.
    assert_eq!(
        projection(&engine, "t1").await["runs"][0]["status"],
        "running"
    );
    // The engine is dropped without a shutdown: the held parent turn is not waited for. The
    // provider's SDK host stops with it, and the CLI with the host.
    drop(engine);
}

/// A batch child (`create_threads` on a bound parent) is a `thread.create` with an
/// `initialMessage`, handed to `Engine::create_thread_in_folder` with the parent's folder. Its
/// own CLI process starts there and gets the first message there. A retry of the same command
/// replays; a folder that is gone is refused and makes no thread and no process.
#[tokio::test(flavor = "current_thread")]
async fn a_batch_child_runs_its_own_claude_cli_in_the_parent_folder() {
    let Some(tools) = tools() else { return };
    let rig = Rig::new(&tools, "batch");
    let folder = rig.dir("work");
    let engine = rig.open();
    accepted(&engine, rig.launch("t1", "hi parent", &folder)).await;
    let p = wait_run(&engine, "t1", "run:t1:1", "completed").await;
    assert_bound(&p, &folder, &rig.project);
    let seen = rig.entries();
    assert_all_in(&seen, &folder, "parent");
    let parent_native = flag_value(of_kind(&seen, "start")[0], "--session-id");

    let mark = rig.mark();
    let command = rig.batch_create("b1", "t1", BATCH_TASK);
    create_in_folder(&engine, command.clone(), &folder)
        .await
        .unwrap_or_else(|e| panic!("the batch child was refused: {e}"));
    let p = wait_run(&engine, "b1", "run:b1:1", "completed").await;
    assert_bound(&p, &folder, &rig.project);
    let seen = rig.since(mark);
    assert_all_in(&seen, &folder, "batch child");
    let starts = of_kind(&seen, "start");
    assert_eq!(
        starts.len(),
        1,
        "the batch child has its own CLI process: {seen:?}"
    );
    let child_native = flag_value(starts[0], "--session-id");
    assert!(child_native.is_some(), "a new conversation: {}", starts[0]);
    assert_ne!(child_native, parent_native, "not the parent's conversation");
    assert_eq!(
        prompts_with(&seen, BATCH_TASK).len(),
        1,
        "the batch child's first message reached its CLI once: {seen:?}"
    );
    assert_eq!(of_kind(&seen, "worker").len(), 1, "{seen:?}");
    assert_bound(&projection(&engine, "t1").await, &folder, &rig.project);

    // The same command again replays: no second thread, run or process.
    let threads = shell_threads(&engine).await.as_array().unwrap().len();
    let mark = rig.mark();
    create_in_folder(&engine, command, &folder)
        .await
        .unwrap_or_else(|e| panic!("the retry was refused: {e}"));
    let p = projection(&engine, "b1").await;
    assert_eq!(
        p["runs"].as_array().map(Vec::len),
        Some(1),
        "a retry makes no second run: {p}"
    );
    assert_eq!(
        shell_threads(&engine).await.as_array().unwrap().len(),
        threads,
        "a retry makes no thread"
    );
    assert!(
        rig.since(mark).is_empty(),
        "the retry reached the CLI: {:?}",
        rig.since(mark)
    );

    // A folder that is gone: refused, no thread, no process.
    let gone = rig.path("gone");
    let mark = rig.mark();
    let refused = create_in_folder(&engine, rig.batch_create("b2", "t1", "hi"), &gone).await;
    assert!(refused.is_err(), "a missing folder was accepted");
    assert!(
        engine
            .get_thread_projection(ThreadId("b2".into()))
            .await
            .is_err()
    );
    assert_eq!(
        shell_threads(&engine).await.as_array().unwrap().len(),
        threads,
        "a refused batch child made a thread"
    );
    assert!(
        rig.since(mark).is_empty(),
        "a refused batch child reached the CLI: {:?}",
        rig.since(mark)
    );
    assert!(!Path::new(&gone).exists(), "the target stays missing");
    engine.shutdown().await;
}
