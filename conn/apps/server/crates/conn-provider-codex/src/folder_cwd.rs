//! The folder a Codex session is bound to, seen by a stand-in `codex app-server`. No CLI, no
//! network, no model. Needs `node`; a test skips without it.
//!
//! Codex starts one shared `app-server` and gives it no working folder (`LaunchSpec.cwd` is
//! `None`). The bound folder reaches Codex as the `cwd` of `thread/start`, `thread/resume`,
//! `config/read` and `turn/start`. So the stand-in records the `cwd` of every request, and
//! these tests compare it with the folder byte for byte. The stand-in also records its own
//! process folder; no test asserts it, because the adapter does not set it.

use std::path::{Path, PathBuf};

use conn_contract::{ProviderThread, from_json, to_json};
use conn_provider::{
    EnsureThreadInput, OpenSessionInput, OpenedSession, Provider, RuntimePolicy, Session,
    TurnInput, TurnMessage,
};
use serde_json::{Value, json};

use crate::{CodexConfig, CodexProvider};

/// A stand-in `codex app-server`. It logs one JSON line per start and per request, and runs
/// every turn to its end.
const STAND_IN: &str = r#"#!/usr/bin/env node
const fs = require("node:fs");
const LOG = __LOG__;
const log = (entry) => fs.appendFileSync(LOG, `${JSON.stringify({ pid: process.pid, ...entry })}\n`);
const write = (o) => process.stdout.write(`${JSON.stringify(o)}\n`);
const thread = { id: "thr-fake", createdAt: 0, updatedAt: 0 };
const answers = {
  initialize: { userAgent: "fake-codex/0.0.0" },
  "thread/start": { thread, model: "m" },
  "thread/resume": { thread, model: "m" },
  "config/read": { config: {} },
};
log({ kind: "start", processCwd: process.cwd(), argv: process.argv.slice(2) });
require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (msg.method === undefined) return;
  log({ kind: "request", method: msg.method, cwd: msg.params?.cwd ?? null });
  if (msg.id === undefined) return;
  if (msg.method === "turn/start") {
    const turn = { id: "turn-1", status: "inProgress", items: [], startedAt: null };
    write({ id: msg.id, result: { turn } });
    write({ method: "item/completed", params: { threadId: "thr-fake", turnId: "turn-1",
      item: { type: "agentMessage", id: "m-1", text: "ok", phase: "final_answer" } } });
    write({ method: "turn/completed", params: { threadId: "thr-fake",
      turn: { id: "turn-1", status: "completed", completedAt: 3 } } });
    return;
  }
  write({ id: msg.id, result: answers[msg.method] ?? {} });
});
process.stdin.on("end", () => process.exit(0));
"#;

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
            "conn-folder-cwd-codex-{name}-{}",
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

    /// A stand-in `codex` and its log, for one run.
    fn stand_in(&self, label: &str) -> (PathBuf, PathBuf) {
        let dir = self.root.join(format!("bin-{}", label.replace(' ', "-")));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("codex");
        let log = dir.join("codex.log");
        conn_support::test_util::executable(
            &binary,
            &STAND_IN.replace("__LOG__", &serde_json::to_string(&log).unwrap()),
        )
        .unwrap();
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

fn node_available() -> bool {
    std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn policy(cwd: &str) -> RuntimePolicy {
    from_json(json!({"runtimeMode": "full-access", "interactionMode": "default", "cwd": cwd}))
        .expect("policy decodes")
}

fn selection() -> conn_contract::ModelSelection {
    from_json(json!({"instanceId": "codex", "model": "gpt-6-luna"})).expect("selection decodes")
}

fn provider(binary: PathBuf, root: &Path) -> CodexProvider {
    CodexProvider::new(
        "codex".into(),
        CodexConfig {
            binary,
            home_path: Some(root.join("codex-home")),
            ..CodexConfig::default()
        },
    )
}

fn turn(thread: &ProviderThread, n: u32, cwd: &str) -> TurnInput {
    TurnInput {
        native_thread_has_turns: None,
        restart_continuation_of_run_id: None,
        app_context: vec![],
        app_thread: from_json(json!({
            "createdBy": "user", "creationSource": "web", "id": "folder-thread", "projectId": "p",
            "title": "folder", "providerInstanceId": "codex",
            "modelSelection": to_json(&selection()),
            "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
            "worktreePath": null, "activeProviderThreadId": null,
            "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": "folder-thread"},
            "forkedFrom": null, "createdAt": "x", "updatedAt": "x", "archivedAt": null,
        }))
        .expect("app thread decodes"),
        thread_id: "folder-thread".into(),
        run_id: format!("run-{n}").as_str().into(),
        run_ordinal: n,
        provider_turn_ordinal: n,
        attempt_id: format!("attempt-{n}").as_str().into(),
        root_node_id: format!("node-{n}").as_str().into(),
        provider_thread: thread.clone(),
        message: TurnMessage {
            created_by: conn_contract::OrchestrationV2Actor::User,
            creation_source: conn_contract::OrchestrationV2CreationSource::Web,
            scheduled_task_id: None,
            sender_thread_id: None,
            message_id: format!("message-{n}").as_str().into(),
            text: "hello".into(),
            attachments: vec![],
        },
        model_selection: selection(),
        runtime_policy: policy(cwd),
    }
}

/// Opens a session in `folder` and starts its thread (`existing` resumes a saved one).
async fn open_thread(
    provider: &CodexProvider,
    folder: &str,
    existing: Option<ProviderThread>,
) -> (
    Box<dyn Session>,
    tokio::sync::mpsc::Receiver<conn_provider::ProviderEvent>,
    ProviderThread,
) {
    let OpenedSession {
        session, events, ..
    } = provider
        .open_session(OpenSessionInput {
            thread_id: "folder-thread".into(),
            provider_session_id: "folder-session".into(),
            model_selection: selection(),
            runtime_policy: policy(folder),
            resume_from_session: None,
            mcp_servers: vec![],
            host: None,
        })
        .await
        .expect("session opens");
    let thread = session
        .ensure_thread(EnsureThreadInput {
            thread_id: "folder-thread".into(),
            title: None,
            model_selection: selection(),
            runtime_policy: policy(folder),
            existing_provider_thread: existing,
        })
        .await
        .expect("the thread starts or resumes");
    (session, events, thread)
}

fn entries(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The `cwd` of every request of `method` in `entries` (a `null` when the request had none).
fn cwds<'a>(entries: &'a [Value], method: &str) -> Vec<&'a Value> {
    entries
        .iter()
        .filter(|e| e["kind"] == "request" && e["method"] == method)
        .map(|e| &e["cwd"])
        .collect()
}

/// The method was sent at least once, and each time with exactly `folder` as its `cwd`.
fn assert_folder(entries: &[Value], method: &str, folder: &str, label: &str) {
    let seen = cwds(entries, method);
    assert!(
        !seen.is_empty(),
        "{label}: no {method} request: {entries:?}"
    );
    for cwd in seen {
        assert_eq!(
            cwd.as_str().map(str::as_bytes),
            Some(folder.as_bytes()),
            "{label}: {method} cwd"
        );
    }
}

/// A fresh session start: `thread/start`, then a turn (`config/read`, `turn/start`).
#[tokio::test(flavor = "current_thread")]
async fn a_fresh_codex_start_carries_the_bound_folder_as_cwd() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let fixture = Fixture::new("fresh");
    for (label, folder) in fixture.folders() {
        let (binary, log) = fixture.stand_in(label);
        let provider = provider(binary, &fixture.root);
        let (session, _events, thread) = open_thread(&provider, folder, None).await;
        session
            .start_turn(turn(&thread, 1, folder))
            .await
            .expect("the turn starts");
        session.close().await;
        let seen = entries(&log);
        assert_eq!(
            seen.iter().filter(|e| e["kind"] == "start").count(),
            1,
            "{label}: one app-server: {seen:?}"
        );
        for method in ["thread/start", "config/read", "turn/start"] {
            assert_folder(&seen, method, folder, label);
        }
        assert!(
            cwds(&seen, "thread/resume").is_empty(),
            "{label}: a fresh start does not resume: {seen:?}"
        );
    }
}

/// A cold start of a saved thread in a new app-server process: `thread/resume` carries the
/// folder, and so does the next turn.
#[tokio::test(flavor = "current_thread")]
async fn a_cold_codex_resume_carries_the_bound_folder_as_cwd() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let fixture = Fixture::new("resume");
    for (label, folder) in fixture.folders() {
        let (binary, log) = fixture.stand_in(label);
        // The first process saves the thread and ends with its last session.
        let first = provider(binary.clone(), &fixture.root);
        let (session, _events, saved) = open_thread(&first, folder, None).await;
        session.close().await;
        assert_eq!(
            first.app_server_pid(),
            None,
            "{label}: the last session stops the app-server"
        );
        // A new provider and a new app-server process, as after a server restart.
        let second = provider(binary, &fixture.root);
        let (session, _events, resumed) = open_thread(&second, folder, Some(saved)).await;
        session
            .start_turn(turn(&resumed, 2, folder))
            .await
            .expect("the turn starts");
        session.close().await;
        let seen = entries(&log);
        assert_eq!(
            seen.iter().filter(|e| e["kind"] == "start").count(),
            2,
            "{label}: two app-server processes: {seen:?}"
        );
        for method in ["thread/start", "thread/resume", "config/read", "turn/start"] {
            assert_folder(&seen, method, folder, label);
        }
        // The resume came from the second process: after the second `start` entry.
        let second_start = seen
            .iter()
            .rposition(|e| e["kind"] == "start")
            .expect("a second start");
        assert!(
            seen.iter()
                .skip(second_start)
                .any(|e| e["kind"] == "request" && e["method"] == "thread/resume"),
            "{label}: the new process got thread/resume: {seen:?}"
        );
    }
}
