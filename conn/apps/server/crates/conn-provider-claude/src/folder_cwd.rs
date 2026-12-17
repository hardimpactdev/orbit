//! The folder a Claude session is bound to, observed in a real process. No model, no network,
//! no account. Needs `node` and the installed SDK host (`helpers/sdk-host/node_modules`); a
//! test skips without them.
//!
//! The Rust adapter does not start the `claude` CLI. It sends the Node SDK host an `open`
//! command whose `options.cwd` is the folder. The host's spawner then runs the CLI through
//! `/bin/sh -c GROUP_WATCH_SCRIPT ... <cwd> <command>`, and that shell does `cd -P` into the
//! folder before it `exec`s the CLI. These tests drive the REAL `ClaudeSession` with the REAL
//! SDK host over a stub `claude` CLI, and read the folder the stub's own process is in.
//!
//! The stub is a Node script written into the test's temp folder at run time. It speaks the
//! CLI's stream-json protocol by replaying the recorded turn `testdata/cli/e01_turn.ndjson`
//! (the same recording the conformance stub replays). On start it logs its `process.cwd()` and
//! its argv. For each user message it logs the message and the folder of a worker it starts
//! (`/bin/sh -c 'pwd -P'`, which inherits the stub's folder). Every logged folder must equal
//! the bound folder byte for byte, for a fresh start and for a cold resume in a new host
//! process and a new CLI process.
//!
//! The engine-level matrix (launch, retry, shared and batch children, removed folders) is in
//! `conn-server/tests/folder_launch_claude_lifecycle.rs`.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use conn_contract::{ProviderThread, from_json, to_json};
use conn_provider::{ProviderEvent, ResumeThreadInput, Session};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::helper::{HelperCommand, claude_host};
use crate::live_tests::{is_terminal, new_thread, turn, until};
use crate::{ClaudeConfig, ClaudeSession};

/// A stub `claude` CLI. It logs one JSON line per start, per user message and per worker. Each
/// line holds the process id and the process folder (`process.cwd()`). A turn whose text holds
/// [`HOLD`] stops after the session's `init` and stays open until an `interrupt` request. The
/// stub exits when its stdin closes.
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

/// The text that keeps a stub turn open until the stub gets an `interrupt`.
const HOLD: &str = "HOLD-THIS-TURN-OPEN";

/// The recorded turn the stub replays.
fn recorded_turn() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/cli/e01_turn.ndjson")
}

/// The SDK host in this checkout, when it is installed (`npm ci` in `helpers/sdk-host`).
fn installed_host() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../helpers/sdk-host");
    let sdk = dir.join("node_modules/@anthropic-ai/claude-agent-sdk/sdk.mjs");
    let script = dir.join("index.mjs");
    (sdk.is_file() && script.is_file()).then_some(script)
}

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
    host: PathBuf,
}

fn tools() -> Option<Tools> {
    let Some(node) = node_path() else {
        eprintln!("skipped: no node");
        return None;
    };
    let Some(host) = installed_host() else {
        eprintln!("skipped: the SDK host is not installed (npm ci in helpers/sdk-host)");
        return None;
    };
    Some(Tools { node, host })
}

/// Writes an executable in a child process, so no thread of this test binary holds a write
/// handle while another test forks (`ETXTBSY` on the stub).
fn write_executable(path: &Path, text: &str) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "stub-writer"])
        .arg(path)
        .env_clear()
        .env("HOME", "")
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "the stub is written");
}

/// A canonical temp tree: a plain folder, and a folder nested in a Git repository (a `.git`
/// folder at the repository root, no `git` run). Removed on drop.
struct Fixture {
    root: PathBuf,
    plain: String,
    nested: String,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "conn-folder-cwd-claude-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let plain = root.join("plain");
        let repo = root.join("repo");
        let nested = repo.join("packages").join("app");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        Self {
            plain: canonical(&plain),
            nested: canonical(&nested),
            root,
        }
    }

    /// The folders to prove, each with a label for failure messages.
    fn folders(&self) -> [(&'static str, &str); 2] {
        [("plain", &self.plain), ("nested in git", &self.nested)]
    }

    /// The stub CLI and its log, for one run.
    fn stub(&self, tools: &Tools, label: &str) -> (PathBuf, PathBuf) {
        let dir = self.root.join(format!("cli-{}", label.replace(' ', "-")));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("claude");
        let log = dir.join("cli.log");
        let script = STUB
            .replace("__NODE__", &tools.node.to_string_lossy())
            .replace("__LOG__", &serde_json::to_string(&log).unwrap())
            .replace(
                "__TURN__",
                &serde_json::to_string(&recorded_turn()).unwrap(),
            )
            .replace("__HOLD__", HOLD);
        write_executable(&binary, &script);
        (binary, log)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The canonical path as text: existing, and without a trailing separator.
fn canonical(path: &Path) -> String {
    let real = std::fs::canonicalize(path).unwrap();
    let text = real.to_str().unwrap().to_owned();
    assert_eq!(real, path, "the fixture path is canonical");
    assert!(!text.ends_with('/'), "{text}");
    text
}

/// The adapter over the real SDK host and the stub CLI. A Claude home that does not exist: a
/// session reads `settings.json` from its home, and the default is `~/.claude`, the real one
/// of whoever runs the tests. The stub writes its transcripts there.
fn config(root: &Path, binary: &Path, host: &Path) -> ClaudeConfig {
    ClaudeConfig {
        binary: binary.to_path_buf(),
        home_path: Some(root.join("claude-home")),
        helper: HelperCommand::from_path(host),
        status_probe: false,
        ..ClaudeConfig::default()
    }
}

/// A new session over a new SDK host process (each `claude_host` is one).
fn open(root: &Path, binary: &Path, host: &Path) -> (ClaudeSession, mpsc::Receiver<ProviderEvent>) {
    let config = config(root, binary, host);
    let helper = claude_host(config.helper.clone(), "claudeAgent");
    let (tx, events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let session = ClaudeSession::open(
        "provider-session-folder".into(),
        "claudeAgent",
        config,
        helper,
        tx,
        vec![],
        Default::default(),
    );
    (session, events)
}

/// Runs one turn to its end, and checks it completed.
async fn run_turn(
    session: &ClaudeSession,
    events: &mut mpsc::Receiver<ProviderEvent>,
    n: u32,
    thread: &ProviderThread,
    text: &str,
    folder: &str,
) {
    session
        .start_turn(turn(n, thread, text, "full-access", folder))
        .await
        .expect("the turn starts");
    let seen = until(events, is_terminal).await;
    let last = seen.last().expect("a terminal event");
    assert_eq!(last["status"], "completed", "turn {n}: {last}");
}

fn entries(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn of_kind<'a>(seen: &'a [Value], kind: &str) -> Vec<&'a Value> {
    seen.iter().filter(|e| e["kind"] == kind).collect()
}

fn same(value: &Value, folder: &str) -> bool {
    value.as_str().map(str::as_bytes) == Some(folder.as_bytes())
}

/// Every log line has the stub's process folder `folder`, and every worker's folder is
/// `folder`. The log must not be empty.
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

/// A fresh start: the first turn starts a CLI whose own folder is the bound folder, and the
/// worker it starts is there too. The CLI starts a new conversation (`--session-id`).
#[tokio::test(flavor = "current_thread")]
async fn a_fresh_claude_start_runs_the_cli_in_the_bound_folder() {
    let Some(tools) = tools() else { return };
    let fixture = Fixture::new("fresh");
    for (label, folder) in fixture.folders() {
        let (binary, log) = fixture.stub(&tools, label);
        let (session, mut events) = open(&fixture.root, &binary, &tools.host);
        let thread = new_thread(&session, "full-access", folder).await;
        run_turn(&session, &mut events, 1, &thread, "hello", folder).await;
        session.close().await;

        let seen = entries(&log);
        assert_all_in(&seen, folder, label);
        let starts = of_kind(&seen, "start");
        assert_eq!(starts.len(), 1, "{label}: one CLI process: {seen:?}");
        assert!(
            flag_value(starts[0], "--session-id").is_some(),
            "{label}: a new conversation: {}",
            starts[0]
        );
        assert!(
            flag_value(starts[0], "--resume").is_none(),
            "{label}: a fresh start does not resume: {}",
            starts[0]
        );
        let users = of_kind(&seen, "user");
        assert_eq!(users.len(), 1, "{label}: one prompt: {seen:?}");
        assert_eq!(users[0]["text"], "hello", "{label}: the prompt arrived");
        assert_eq!(of_kind(&seen, "worker").len(), 1, "{label}: {seen:?}");
    }
}

/// A warm follow-up goes to the same CLI process: no second start, and the worker of the
/// second prompt is in the folder too.
#[tokio::test(flavor = "current_thread")]
async fn a_warm_claude_follow_up_stays_in_the_bound_folder_without_a_new_cli() {
    let Some(tools) = tools() else { return };
    let fixture = Fixture::new("warm");
    for (label, folder) in fixture.folders() {
        let (binary, log) = fixture.stub(&tools, label);
        let (session, mut events) = open(&fixture.root, &binary, &tools.host);
        let thread = new_thread(&session, "full-access", folder).await;
        run_turn(&session, &mut events, 1, &thread, "hello", folder).await;
        run_turn(&session, &mut events, 2, &thread, "again warm", folder).await;
        session.close().await;

        let seen = entries(&log);
        assert_all_in(&seen, folder, label);
        assert_eq!(
            of_kind(&seen, "start").len(),
            1,
            "{label}: the warm turn reused the CLI: {seen:?}"
        );
        let users = of_kind(&seen, "user");
        assert_eq!(users.len(), 2, "{label}: two prompts: {seen:?}");
        assert_eq!(users[1]["text"], "again warm", "{label}");
        assert_eq!(of_kind(&seen, "worker").len(), 2, "{label}: {seen:?}");
    }
}

/// A cold start of a saved conversation in a new host process and a new CLI process (as after
/// a server restart): the CLI resumes the saved native id, and its own folder is the bound
/// folder.
#[tokio::test(flavor = "current_thread")]
async fn a_cold_claude_resume_runs_a_new_cli_in_the_bound_folder() {
    let Some(tools) = tools() else { return };
    let fixture = Fixture::new("resume");
    for (label, folder) in fixture.folders() {
        let (binary, log) = fixture.stub(&tools, label);
        let (session, mut events) = open(&fixture.root, &binary, &tools.host);
        let saved: ProviderThread = new_thread(&session, "full-access", folder).await;
        run_turn(&session, &mut events, 1, &saved, "hello", folder).await;
        session.close().await;
        let native = to_json(&saved)["nativeThreadRef"]["nativeId"]
            .as_str()
            .expect("a native id")
            .to_owned();

        // A new session over a new host process and a new CLI process.
        let (session, mut events) = open(&fixture.root, &binary, &tools.host);
        let policy = from_json(
            json!({"runtimeMode": "full-access", "interactionMode": "default", "cwd": folder}),
        )
        .expect("policy decodes");
        let resumed = session
            .resume_thread(ResumeThreadInput {
                provider_thread: saved,
                thread_id: Some("thread-live".into()),
                model_selection: None,
                runtime_policy: Some(policy),
            })
            .await
            .expect("the saved thread resumes");
        run_turn(&session, &mut events, 2, &resumed, "again", folder).await;
        session.close().await;

        let seen = entries(&log);
        assert_all_in(&seen, folder, label);
        let starts = of_kind(&seen, "start");
        assert_eq!(starts.len(), 2, "{label}: two CLI processes: {seen:?}");
        assert_ne!(starts[0]["pid"], starts[1]["pid"], "{label}: a new process");
        assert_eq!(
            flag_value(starts[0], "--session-id").as_deref(),
            Some(native.as_str()),
            "{label}: the first start names the conversation"
        );
        assert_eq!(
            flag_value(starts[1], "--resume").as_deref(),
            Some(native.as_str()),
            "{label}: the second resumes the saved conversation: {}",
            starts[1]
        );
        let users = of_kind(&seen, "user");
        assert_eq!(users.len(), 2, "{label}: two prompts: {seen:?}");
        assert_eq!(users[1]["text"], "again", "{label}");
        assert_eq!(of_kind(&seen, "worker").len(), 2, "{label}: {seen:?}");
    }
}
