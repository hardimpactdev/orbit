//! The folder an ACP session (Grok and Antigravity) is bound to, seen by a stand-in agent. No
//! agent CLI, no network, no account. Needs `node`; a test skips without it.
//!
//! The real provider starts the agent with `LaunchSpec.cwd` set to the folder and sends the
//! same folder as the `cwd` of `session/new` and `session/load`. The stand-in records its own
//! process folder (`process.cwd()`) at start and the `cwd` of every request. Each test compares
//! them with the folder byte for byte.
//!
//! Not covered: `session/resume`. The stand-in advertises `loadSession` only, so a saved
//! conversation comes back through `session/load`, the path Grok always takes.

use std::path::{Path, PathBuf};

use conn_contract::{ProviderThread, from_json, to_json};
use conn_provider::{
    EnsureThreadInput, OpenSessionInput, OpenedSession, Provider, ResumeThreadInput, RuntimePolicy,
    Session,
};
use serde_json::{Value, json};

use crate::{AcpConfig, AcpProvider, AntigravityConfig, AntigravityProvider, GROK};

mod provider_pin;

/// A stand-in ACP agent. It logs one JSON line per start and per request, and gives each
/// process its own session id, so a new process never owns a saved one.
const STAND_IN: &str = r#"#!/usr/bin/env node
const fs = require("node:fs");
const LOG = __LOG__;
const log = (entry) => fs.appendFileSync(LOG, `${JSON.stringify({ pid: process.pid, ...entry })}\n`);
const write = (o) => process.stdout.write(`${JSON.stringify(o)}\n`);
const sessionId = `stub-session-${process.pid}`;
log({ kind: "start", processCwd: process.cwd(), argv: process.argv.slice(2) });
require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (msg.method === undefined || msg.id === undefined) return;
  log({ kind: "request", method: msg.method, cwd: msg.params?.cwd ?? null,
        sessionId: msg.params?.sessionId ?? null });
  let result = {};
  if (msg.method === "initialize")
    result = { protocolVersion: 1, agentCapabilities: { loadSession: true } };
  else if (msg.method === "session/new") result = { sessionId };
  write({ jsonrpc: "2.0", id: msg.id, result });
});
process.stdin.on("end", () => process.exit(0));
"#;

#[derive(Clone, Copy)]
enum Agent {
    Grok,
    Antigravity,
}

impl Agent {
    fn instance(self) -> &'static str {
        match self {
            Self::Grok => "grok",
            Self::Antigravity => "antigravity",
        }
    }

    /// A model of each flavor. Grok's goes out as a switch, which the agent answers.
    fn model(self) -> &'static str {
        match self {
            Self::Grok => "grok-build",
            Self::Antigravity => "antigravity-default",
        }
    }

    /// The executable name; `grok` is a provider CLI name, so the spawn guard needs the stub
    /// to sit under the temp folder, as it does.
    fn binary(self) -> &'static str {
        match self {
            Self::Grok => "grok",
            Self::Antigravity => "agy",
        }
    }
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
        let root =
            std::env::temp_dir().join(format!("conn-folder-cwd-acp-{name}-{}", std::process::id()));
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

    /// A stand-in agent and its log, for one run.
    fn stand_in(&self, agent: Agent, label: &str) -> (PathBuf, PathBuf) {
        let dir = self.root.join(format!("bin-{}", label.replace(' ', "-")));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join(agent.binary());
        let log = dir.join("agent.log");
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

fn selection(agent: Agent) -> conn_contract::ModelSelection {
    from_json(json!({"instanceId": agent.instance(), "model": agent.model()}))
        .expect("selection decodes")
}

/// The real provider of `agent`, over the stand-in `binary`. Antigravity keeps its profile in
/// a state folder of its own below the fixture.
fn provider(agent: Agent, binary: &Path, root: &Path) -> Box<dyn Provider> {
    match agent {
        Agent::Grok => Box::new(AcpProvider::new(
            "grok".into(),
            &GROK,
            AcpConfig {
                binary: binary.display().to_string(),
                ..AcpConfig::default()
            },
        )),
        Agent::Antigravity => Box::new(AntigravityProvider::for_instance(
            "antigravity".into(),
            AntigravityConfig {
                state_dir: root.join("state"),
                attachments_dir: None,
                self_command: Some("/conn-server".into()),
                model_manifest: Default::default(),
                status_notifier: Default::default(),
                tool_results: None,
            },
            Some(&json!({"enabled": true, "config": {"binaryPath": binary.display().to_string()}})),
        )),
    }
}

/// Opens a session in `folder`, and starts a new thread in it.
async fn start(
    agent: Agent,
    provider: &dyn Provider,
    folder: &str,
    provider_session: &str,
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
            provider_session_id: provider_session.into(),
            model_selection: selection(agent),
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
            model_selection: selection(agent),
            runtime_policy: policy(folder),
            existing_provider_thread: None,
        })
        .await
        .expect("thread starts");
    (session, events, thread)
}

fn entries(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn same(value: &Value, folder: &str) -> bool {
    value.as_str().map(str::as_bytes) == Some(folder.as_bytes())
}

/// Every agent process started in `folder`, and every `session/new` and `session/load` named
/// `folder`. Returns the number of agent starts.
fn assert_folder(seen: &[Value], folder: &str, label: &str) -> usize {
    let starts: Vec<&Value> = seen.iter().filter(|e| e["kind"] == "start").collect();
    assert!(!starts.is_empty(), "{label}: no agent start: {seen:?}");
    for start in &starts {
        assert!(
            same(&start["processCwd"], folder),
            "{label}: the agent's process folder is {}, not {folder}",
            start["processCwd"]
        );
    }
    let setups: Vec<&Value> = seen
        .iter()
        .filter(|e| e["kind"] == "request")
        .filter(|e| e["method"] == "session/new" || e["method"] == "session/load")
        .collect();
    assert!(!setups.is_empty(), "{label}: no session setup: {seen:?}");
    for setup in setups {
        assert!(
            same(&setup["cwd"], folder),
            "{label}: {} cwd is {}, not {folder}",
            setup["method"],
            setup["cwd"]
        );
    }
    starts.len()
}

/// A fresh session start: the agent process and `session/new` are in the folder.
async fn fresh(agent: Agent, name: &str) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let fixture = Fixture::new(name);
    for (label, folder) in fixture.folders() {
        let (binary, log) = fixture.stand_in(agent, label);
        let provider = provider(agent, &binary, &fixture.root);
        let (session, _events, _thread) =
            start(agent, provider.as_ref(), folder, "session-1").await;
        session.close().await;
        let seen = entries(&log);
        assert_eq!(assert_folder(&seen, folder, label), 1, "{label}: {seen:?}");
        assert!(
            !seen.iter().any(|e| e["method"] == "session/load"),
            "{label}: a fresh start loads nothing: {seen:?}"
        );
    }
}

/// A cold start of a saved conversation: a new provider and a new agent process (as after a
/// server restart) start in the folder, and `session/load` names the folder and the saved id.
async fn cold_resume(agent: Agent, name: &str) {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let fixture = Fixture::new(name);
    for (label, folder) in fixture.folders() {
        let (binary, log) = fixture.stand_in(agent, label);
        let first = provider(agent, &binary, &fixture.root);
        let (session, _events, saved) = start(agent, first.as_ref(), folder, "session-1").await;
        session.close().await;
        let native = to_json(&saved)["nativeThreadRef"]["nativeId"]
            .as_str()
            .expect("a native id")
            .to_owned();

        let second = provider(agent, &binary, &fixture.root);
        let OpenedSession {
            session,
            events: _events,
            ..
        } = second
            .open_session(OpenSessionInput {
                thread_id: "folder-thread".into(),
                provider_session_id: "session-2".into(),
                model_selection: selection(agent),
                runtime_policy: policy(folder),
                resume_from_session: None,
                mcp_servers: vec![],
                host: None,
            })
            .await
            .expect("session opens");
        session
            .resume_thread(ResumeThreadInput {
                provider_thread: saved,
                thread_id: Some("folder-thread".into()),
                model_selection: Some(selection(agent)),
                runtime_policy: Some(policy(folder)),
            })
            .await
            .expect("the saved thread resumes");
        session.close().await;

        let seen = entries(&log);
        assert_eq!(assert_folder(&seen, folder, label), 2, "{label}: {seen:?}");
        let loads: Vec<&Value> = seen
            .iter()
            .filter(|e| e["kind"] == "request" && e["method"] == "session/load")
            .collect();
        assert_eq!(loads.len(), 1, "{label}: one session/load: {seen:?}");
        assert_eq!(
            loads[0]["sessionId"].as_str(),
            Some(native.as_str()),
            "{label}: loads the saved conversation"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_fresh_grok_start_runs_the_agent_in_the_bound_folder() {
    fresh(Agent::Grok, "grok-fresh").await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_cold_grok_resume_runs_the_agent_in_the_bound_folder() {
    cold_resume(Agent::Grok, "grok-resume").await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_fresh_antigravity_start_runs_the_agent_in_the_bound_folder() {
    fresh(Agent::Antigravity, "agy-fresh").await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_cold_antigravity_resume_runs_the_agent_in_the_bound_folder() {
    cold_resume(Agent::Antigravity, "agy-resume").await;
}
