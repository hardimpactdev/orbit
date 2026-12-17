//! The folder a Claude session is bound to, seen by a stand-in SDK host. No CLI, no model, no
//! network. Needs `node`; a test skips without it.
//!
//! The Rust adapter does not start the `claude` CLI. It sends the Node SDK host an `open`
//! command whose `options.cwd` is the folder, and the host's spawner enters that folder
//! before it starts the CLI. These tests prove the first half: the real `ClaudeSession`
//! hands the folder to the host byte for byte, for a fresh start and for a cold resume in a
//! new host process. The host's own `cd -P` is not run here (see the report of this slice).

use std::path::{Path, PathBuf};

use conn_contract::{ProviderThread, from_json, to_json};
use conn_provider::{ResumeThreadInput, Session};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::helper::{Helper, HelperCommand, claude_host};
use crate::live_tests::{new_thread, turn};
use crate::{ClaudeConfig, ClaudeSession};

/// A stand-in SDK host. It logs one JSON line per `open` (its `cwd` and `resume`) and per host
/// start, answers every request, and ends a query 50 ms after `close` or `abort`.
const STAND_IN: &str = r#"
import * as fs from "node:fs";
import { createInterface } from "node:readline";
const LOG = __LOG__;
const log = (entry) => fs.appendFileSync(LOG, `${JSON.stringify({ pid: process.pid, ...entry })}\n`);
const write = (o) => process.stdout.write(`${JSON.stringify(o)}\n`);
const reply = (id, value) => write({ ch: "reply", id, ok: true, value });
const sessions = new Map();
log({ kind: "host", processCwd: process.cwd() });
write({ ch: "host", t: "ready", protocol: 1, node: process.versions.node });
createInterface({ input: process.stdin }).on("line", (line) => {
  const cmd = JSON.parse(line);
  switch (cmd.t) {
    case "open":
      sessions.set(cmd.sessionId, { driver: cmd.driver, instanceId: cmd.instanceId, sessionId: cmd.sessionId });
      log({ kind: "open", cwd: cmd.options.cwd ?? null, resume: cmd.options.resume ?? null });
      break;
    case "input":
    case "call":
      reply(cmd.id, null);
      break;
    case "fn":
      reply(cmd.id, cmd.name === "resolveSettings" ? { effective: {}, provenance: {}, sources: [] } : null);
      break;
    case "abort":
    case "close": {
      const session = sessions.get(cmd.sessionId);
      if (session !== undefined)
        setTimeout(() => write({ ch: "sdk", t: "end", ...session }), 50);
      break;
    }
    case "shutdown":
      process.exit(0);
  }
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

    /// The stand-in host's script and log, for one run.
    fn stand_in(&self, label: &str) -> (PathBuf, PathBuf) {
        let dir = self.root.join(format!("host-{}", label.replace(' ', "-")));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-host.mjs");
        let log = dir.join("host.log");
        std::fs::write(
            &script,
            STAND_IN.replace("__LOG__", &serde_json::to_string(&log).unwrap()),
        )
        .unwrap();
        (script, log)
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

/// A Claude home that does not exist: a session reads `settings.json` from its home, and the
/// default is `~/.claude`, the real one of whoever runs the tests.
fn config(root: &Path) -> ClaudeConfig {
    ClaudeConfig {
        home_path: Some(root.join("claude-home")),
        ..ClaudeConfig::default()
    }
}

fn open(
    script: &Path,
    root: &Path,
) -> (
    ClaudeSession,
    Helper,
    mpsc::Receiver<conn_provider::ProviderEvent>,
) {
    let helper = claude_host(HelperCommand::from_path(script), "claudeAgent");
    let (tx, events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let session = ClaudeSession::open(
        "provider-session-folder".into(),
        "claudeAgent",
        config(root),
        helper.clone(),
        tx,
        vec![],
        Default::default(),
    );
    (session, helper, events)
}

fn opens(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["kind"] == "open")
        .collect()
}

fn assert_cwd(open: &Value, folder: &str, label: &str) {
    assert_eq!(
        open["cwd"].as_str().map(str::as_bytes),
        Some(folder.as_bytes()),
        "{label}: options.cwd of {open}"
    );
}

/// A fresh start: the first turn opens a query whose `cwd` is the folder, with no resume.
#[tokio::test(flavor = "current_thread")]
async fn a_fresh_claude_start_hands_the_bound_folder_to_the_sdk_host() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let fixture = Fixture::new("fresh");
    for (label, folder) in fixture.folders() {
        let (script, log) = fixture.stand_in(label);
        let (session, _helper, _events) = open(&script, &fixture.root);
        let thread = new_thread(&session, "full-access", folder).await;
        session
            .start_turn(turn(1, &thread, "hello", "full-access", folder))
            .await
            .expect("the turn starts");
        session.close().await;
        let seen = opens(&log);
        assert_eq!(seen.len(), 1, "{label}: one query: {seen:?}");
        assert_cwd(&seen[0], folder, label);
        assert_eq!(seen[0]["resume"], Value::Null, "{label}: a fresh query");
    }
}

/// A cold start of a saved conversation in a new host process (as after a server restart):
/// the query resumes the saved native id, and its `cwd` is the folder.
#[tokio::test(flavor = "current_thread")]
async fn a_cold_claude_resume_hands_the_bound_folder_to_the_sdk_host() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let fixture = Fixture::new("resume");
    for (label, folder) in fixture.folders() {
        let (script, log) = fixture.stand_in(label);
        let (session, _helper, _events) = open(&script, &fixture.root);
        let saved: ProviderThread = new_thread(&session, "full-access", folder).await;
        session
            .start_turn(turn(1, &saved, "hello", "full-access", folder))
            .await
            .expect("the first turn starts");
        session.close().await;
        let native = to_json(&saved)["nativeThreadRef"]["nativeId"]
            .as_str()
            .expect("a native id")
            .to_owned();

        // A new session over a new host process.
        let (session, _helper, _events) = open(&script, &fixture.root);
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
        session
            .start_turn(turn(2, &resumed, "again", "full-access", folder))
            .await
            .expect("the second turn starts");
        session.close().await;

        let seen = opens(&log);
        assert_eq!(seen.len(), 2, "{label}: two queries: {seen:?}");
        assert_cwd(&seen[0], folder, label);
        assert_cwd(&seen[1], folder, label);
        assert_eq!(
            seen[0]["resume"],
            Value::Null,
            "{label}: the first is fresh"
        );
        assert_eq!(
            seen[1]["resume"].as_str(),
            Some(native.as_str()),
            "{label}: the second resumes the saved conversation"
        );
    }
}
