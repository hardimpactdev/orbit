//! Claude's rules in the provider admission hook (Phase 2E-21): one check in the engine's
//! dispatch refuses a Claude selection whose model the instance does not list now, or whose
//! explicit effort the selected model does not list (the listing already drops efforts above an instance's `maxEffortLevel` cap),
//! on every command path that starts work with a target selection or saves one. A refusal names
//! the instance, the model, and the refused value with the allowed choices, never the prompt.
//! It leaves no thread row, worktree, session, message or run, and dispatches nothing to the
//! provider. An accepted command's receipt still replays after the listing changes.
//!
//! A fork and a restart continuation carry no new selection: they reuse the source run's
//! accepted one, as a replay does, so the hook does not check them.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::engine::DispatchError;

/// The default Claude instance.
const CLAUDE: &str = "claudeAgent";
/// A custom Claude instance with its own ID and a `maxEffortLevel: medium` cap.
const WORK: &str = "claude-work";
/// A Codex instance, for the shape parity of the public refusal.
const CODEX: &str = "codex";
const MODEL: &str = "claude-opus-5-5";
/// Text that a refusal must never repeat.
const PROMPT: &str = "private prompt text 9c1e";

/// A Claude model whose `effort` select offers `efforts`, with the Ultracode toggle.
fn claude_model(slug: &str, efforts: &[&str]) -> Value {
    let options: Vec<Value> = efforts.iter().map(|e| json!({"id": e})).collect();
    json!({"slug": slug, "name": slug, "capabilities": {"optionDescriptors": [
        {"id": "effort", "type": "select", "label": "Effort", "options": options},
        {"id": "ultracode", "type": "boolean", "label": "Ultracode"},
        {"id": "thinking", "type": "boolean", "label": "Thinking"},
    ]}})
}

/// The listing entry of a Claude instance whose main model offers `efforts`, with models that
/// list no usable effort choices.
fn claude_entry(instance: &str, efforts: &[&str]) -> Value {
    json!({
        "instanceId": instance, "driver": "claudeAgent", "enabled": true, "status": "ready",
        "version": "2.1.200",
        "models": [
            claude_model(MODEL, efforts),
            {"slug": "legacy", "name": "legacy", "capabilities": {"optionDescriptors": []}},
            claude_model("empty", &[]),
            claude_model("blank-ids", &["", "  "]),
            {"slug": "toggle", "name": "toggle", "capabilities": {"optionDescriptors": [
                {"id": "effort", "type": "boolean", "label": "Effort"}]}},
        ],
    })
}

fn codex_entry() -> Value {
    json!({
        "instanceId": CODEX, "driver": "codex", "enabled": true, "status": "ready",
        "models": [{"slug": "gpt-6-astra", "name": "Astra", "capabilities": {"optionDescriptors": [
            {"id": "reasoningEffort", "type": "select", "label": "Reasoning",
                "options": [{"id": "low"}]}]}}],
    })
}

/// `claudeAgent` offers low to xhigh; `claude-work` is capped at medium.
fn full_listing() -> Vec<Value> {
    vec![
        claude_entry(CLAUDE, &["low", "medium", "high", "xhigh"]),
        claude_entry(WORK, &["low", "medium"]),
        codex_entry(),
    ]
}

/// A selection of `model` on `instance` with `options` as given (array, object form or absent).
fn selection(instance: &str, model: &str, options: Option<Value>) -> Value {
    let mut s = json!({"instanceId": instance, "model": model});
    if let Some(options) = options {
        s["options"] = options;
    }
    s
}

fn effort(value: &str) -> Option<Value> {
    Some(json!([{"id": "effort", "value": value}]))
}

/// MCP's object form, which the engine normalizes to the array.
fn object_effort(value: &str) -> Option<Value> {
    Some(json!({" effort ": format!(" {value} ")}))
}

/// The listing the hook reads, the host's own admission, and the worktrees it made.
#[derive(Default)]
struct SelectionHost {
    listing: Mutex<Vec<Value>>,
    disabled: Mutex<HashSet<String>>,
    provisioned: AtomicUsize,
    discarded: AtomicUsize,
}

impl crate::EngineHost for SelectionHost {
    fn provider_listing(&self) -> Option<Vec<Value>> {
        Some(self.listing.lock().unwrap().clone())
    }

    fn provider_instance_enabled(&self, _project_id: Option<&str>, instance_id: &str) -> bool {
        !self.disabled.lock().unwrap().contains(instance_id)
    }

    fn provision_worktree(
        &self,
        request: crate::WorktreeRequest,
    ) -> crate::BoxFuture<'_, Result<crate::ProvisionedWorktree, String>> {
        self.provisioned.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(crate::ProvisionedWorktree {
            path: format!("/tmp/worktrees/{}", request.thread_id),
            branch: format!("conn/{}", request.thread_id),
        })))
    }

    fn discard_worktree(
        &self,
        _thread_id: String,
        _project_root: String,
        _worktree: crate::ProvisionedWorktree,
        _refused: Option<String>,
    ) -> crate::BoxFuture<'_, Result<(), String>> {
        self.discarded.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(())))
    }
}

struct ConnServer {
    _db: TempDb,
    engine: SqliteEngine,
    host: Arc<SelectionHost>,
    claude: Arc<FakeProvider>,
    work: Arc<FakeProvider>,
    codex: Arc<FakeProvider>,
}

impl ConnServer {
    fn new(name: &str) -> Self {
        let db = TempDb::new(&format!("claude-selection-{name}"));
        let host = Arc::new(SelectionHost::default());
        *host.listing.lock().unwrap() = full_listing();
        let claude = Arc::new(FakeProvider::new(CLAUDE).with_driver("claudeAgent"));
        let work = Arc::new(FakeProvider::new(WORK).with_driver("claudeAgent"));
        let codex = Arc::new(FakeProvider::new(CODEX).with_driver("codex"));
        let mut config = EngineConfig::new(db.path());
        config.home = Some(db.0.join("home"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.providers = vec![claude.clone(), work.clone(), codex.clone()];
        config.host = Some(host.clone());
        Self {
            engine: SqliteEngine::open(config).unwrap(),
            _db: db,
            host,
            claude,
            work,
            codex,
        }
    }

    fn set_listing(&self, listing: Vec<Value>) {
        *self.host.listing.lock().unwrap() = listing;
    }

    /// Dispatches `command` as the engine's callers do; `Err` is the refusal's text.
    async fn send(&self, command: Value) -> Result<bool, String> {
        match self.engine.inner().dispatch_value(command).await {
            Ok((_, replayed)) => Ok(replayed),
            Err(
                DispatchError::Rejected(m)
                | DispatchError::ThreadArchived(m)
                | DispatchError::InVoiceCall(m)
                | DispatchError::SelectionRefused(crate::commands::SelectionRefusal {
                    message: m,
                    ..
                }),
            ) => Err(m),
            Err(DispatchError::Internal(m) | DispatchError::StoreBusy(m)) => {
                panic!("internal: {m}")
            }
        }
    }

    async fn refused(&self, command: Value) -> String {
        match self.send(command).await {
            Err(refusal) => refusal,
            Ok(replayed) => panic!("expected a refusal, the command was accepted ({replayed})"),
        }
    }

    /// Provider turns started and sessions opened, on every instance.
    fn provider_work(&self) -> (usize, usize) {
        let providers = [&self.claude, &self.work, &self.codex];
        let starts = providers
            .iter()
            .map(|p| {
                p.calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| c.starts_with("start"))
                    .count()
            })
            .sum();
        let sessions = providers
            .iter()
            .map(|p| p.sessions.load(Ordering::SeqCst))
            .sum();
        (starts, sessions)
    }

    async fn thread(&self, thread: &str) -> Option<Value> {
        self.engine.thread_record(thread.to_owned()).await.unwrap()
    }

    /// (user messages, runs) of a thread.
    async fn records(&self, thread: &str) -> (usize, usize) {
        let p = projection(&self.engine, thread).await;
        (user_messages(&p), record_count(&p, "runs"))
    }

    async fn create_idle(&self, thread: &str, selection: Value) {
        let mut c = create(thread, &format!("create-{thread}"));
        c["modelSelection"] = selection;
        self.send(c).await.unwrap();
    }

    /// Creates `thread` on `claudeAgent` and runs one turn, so it holds a provider session.
    async fn with_session(&self, thread: &str) -> String {
        self.create_idle(thread, selection(CLAUDE, MODEL, effort("high")))
            .await;
        self.send(message(thread, &format!("first-{thread}"), "first"))
            .await
            .unwrap();
        let run = first_run(&self.engine, thread).await;
        run_to_end(&self.engine, thread, &run).await;
        run
    }
}

async fn first_run(engine: &SqliteEngine, thread: &str) -> String {
    projection(engine, thread).await["runs"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn with_selection(mut command: Value, selection: Value) -> Value {
    command["modelSelection"] = selection;
    command
}

fn queued(mut command: Value) -> Value {
    command["dispatchMode"] = json!({"type": "queue_after_active"});
    command
}

fn model_set(thread: &str, command: &str, selection: Value) -> Value {
    json!({"type": "thread.model-selection.set", "commandId": command, "threadId": thread,
        "modelSelection": selection})
}

fn switch(thread: &str, command: &str, selection: Value) -> Value {
    json!({"type": "provider.switch", "commandId": command, "threadId": thread,
        "modelSelection": selection})
}

/// The refusal's public bounds: one line within 512 bytes that never holds the prompt.
fn assert_bounded(refusal: &str) {
    assert!(!refusal.contains(PROMPT), "{refusal}");
    assert!(refusal.len() <= 512, "{refusal}");
    assert!(!refusal.chars().any(char::is_control), "{refusal}");
}

/// An effort refusal names the instance, the model, the refused value and the allowed choices.
fn assert_effort(refusal: &str, instance: &str, rejected: &str, allowed: &str) {
    assert_eq!(
        refusal,
        format!(
            "Model {MODEL} on Claude instance {instance} does not support effort \
             \"{rejected}\". Choose one of: {allowed}."
        )
    );
    assert_bounded(refusal);
}

/// Thread create, as a direct `thread.create` with a first message and as a worktree launch:
/// a refused effort or model leaves no thread row, worktree, session or provider turn.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_thread_create() {
    let s = ConnServer::new("create");
    let mut c = create("t-create", "create-1");
    c["initialMessage"] = json!({"messageId": "m-1", "text": PROMPT, "attachments": []});
    // An unsupported explicit effort, in the array and the object form.
    c["modelSelection"] = selection(CLAUDE, MODEL, effort("max"));
    assert_effort(
        &s.refused(c.clone()).await,
        CLAUDE,
        "max",
        "low, medium, high, xhigh",
    );
    // A capped effort on the custom instance.
    let mut capped = c.clone();
    capped["modelSelection"] = selection(WORK, MODEL, object_effort("high"));
    assert_effort(&s.refused(capped).await, WORK, "high", "low, medium");
    // The first message's own selection is checked too.
    let mut inner = c.clone();
    inner["modelSelection"] = selection(CLAUDE, MODEL, None);
    inner["initialMessage"]["modelSelection"] = selection(CLAUDE, MODEL, effort("max"));
    assert_effort(
        &s.refused(inner).await,
        CLAUDE,
        "max",
        "low, medium, high, xhigh",
    );
    assert!(s.thread("t-create").await.is_none());

    // A worktree launch is refused before its worktree is made.
    let mut launch = launch_input("launch-1", "t-launch", PROMPT);
    launch["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    launch["modelSelection"] = selection(WORK, MODEL, effort("xhigh"));
    let refusal = launch_refusal(s.engine.launch_thread(launch.clone()).await);
    assert_effort(&refusal, WORK, "xhigh", "low, medium");
    assert!(s.thread("t-launch").await.is_none());
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 0);
    assert_eq!(s.host.discarded.load(Ordering::SeqCst), 0);
    assert_eq!(s.provider_work(), (0, 0));

    // Accepted: an omitted effort runs; a listed effort and a listed capped one are saved.
    c["modelSelection"] = selection(CLAUDE, MODEL, None);
    s.send(c).await.unwrap();
    let run = first_run(&s.engine, "t-create").await;
    assert_eq!(
        run_to_end(&s.engine, "t-create", &run).await["runs"][0]["status"],
        "completed"
    );
    s.create_idle("t-listed", selection(CLAUDE, MODEL, effort("xhigh")))
        .await;
    s.create_idle("t-object", selection(WORK, MODEL, object_effort("medium")))
        .await;
    assert_eq!(
        s.thread("t-object").await.unwrap()["modelSelection"],
        selection(WORK, MODEL, effort("medium"))
    );
    launch["modelSelection"] = selection(WORK, MODEL, effort("medium"));
    s.engine.launch_thread(launch).await.unwrap();
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 1);
}

/// `provider.switch` to a capped effort is refused and leaves the thread on its instance with
/// its session.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_provider_switch() {
    let s = ConnServer::new("switch");
    s.with_session("t1").await;
    let before = s.thread("t1").await.unwrap();
    let closed = s.claude.closed.load(Ordering::SeqCst);
    for target in [
        selection(WORK, MODEL, effort("high")),
        selection(WORK, MODEL, object_effort("high")),
    ] {
        let refusal = s.refused(switch("t1", "switch-1", target)).await;
        assert_effort(&refusal, WORK, "high", "low, medium");
    }
    let after = s.thread("t1").await.unwrap();
    assert_eq!(after["providerInstanceId"], CLAUDE);
    assert_eq!(after["modelSelection"], before["modelSelection"]);
    assert_eq!(s.claude.closed.load(Ordering::SeqCst), closed);
    assert_eq!(s.work.sessions.load(Ordering::SeqCst), 0);
    // The same command ID goes through once corrected: a refusal is not recorded.
    s.send(switch(
        "t1",
        "switch-1",
        selection(WORK, MODEL, effort("medium")),
    ))
    .await
    .unwrap();
    assert_eq!(s.thread("t1").await.unwrap()["providerInstanceId"], WORK);
}

/// `thread.model-selection.set` with a live provider session: a refused selection is not
/// applied to the session and does not change the thread.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_set_with_session() {
    let s = ConnServer::new("set-session");
    s.with_session("t1").await;
    assert_eq!(s.claude.sessions.load(Ordering::SeqCst), 1);
    let saved = s.thread("t1").await.unwrap()["modelSelection"].clone();
    for (n, target) in [
        selection(CLAUDE, MODEL, effort("max")),
        selection(CLAUDE, MODEL, object_effort("max")),
    ]
    .into_iter()
    .enumerate()
    {
        let refusal = s
            .refused(model_set("t1", &format!("set-{n}"), target))
            .await;
        assert_effort(&refusal, CLAUDE, "max", "low, medium, high, xhigh");
    }
    // A change to the capped custom instance is a switch: its choices apply.
    assert_effort(
        &s.refused(model_set(
            "t1",
            "set-work",
            selection(WORK, MODEL, effort("high")),
        ))
        .await,
        WORK,
        "high",
        "low, medium",
    );
    assert_eq!(s.thread("t1").await.unwrap()["modelSelection"], saved);
    assert!(s.claude.applied_selections.lock().unwrap().is_empty());
    assert_eq!(s.claude.closed.load(Ordering::SeqCst), 0);
    s.send(model_set(
        "t1",
        "set-0",
        selection(CLAUDE, MODEL, effort("xhigh")),
    ))
    .await
    .unwrap();
    assert_eq!(
        s.thread("t1").await.unwrap()["modelSelection"],
        selection(CLAUDE, MODEL, effort("xhigh"))
    );
}

/// `thread.model-selection.set` on an idle thread with no session, through the engine's
/// public dispatch too.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_set_without_session() {
    let s = ConnServer::new("set-idle");
    s.create_idle("t1", selection(WORK, MODEL, None)).await;
    assert_effort(
        &s.refused(model_set(
            "t1",
            "set-1",
            selection(WORK, MODEL, object_effort("high")),
        ))
        .await,
        WORK,
        "high",
        "low, medium",
    );
    // The public contract path reaches the same hook.
    let public = s
        .engine
        .dispatch(
            from_json(model_set(
                "t1",
                "set-3",
                selection(WORK, MODEL, effort("xhigh")),
            ))
            .unwrap(),
        )
        .await;
    let Err(EngineError::Rejected(error)) = public else {
        panic!("expected a refusal");
    };
    assert_effort(
        to_json(&error)["detail"].as_str().unwrap(),
        WORK,
        "xhigh",
        "low, medium",
    );
    assert_eq!(
        s.thread("t1").await.unwrap()["modelSelection"],
        selection(WORK, MODEL, None)
    );
    assert_eq!(s.provider_work(), (0, 0));
    s.send(model_set(
        "t1",
        "set-4",
        selection(WORK, MODEL, effort("low")),
    ))
    .await
    .unwrap();
    s.send(model_set("t1", "set-5", selection(WORK, MODEL, None)))
        .await
        .unwrap();
    assert_eq!(
        s.thread("t1").await.unwrap()["modelSelection"],
        selection(WORK, MODEL, None)
    );
}

/// An idle thread's first run checks its saved selection against the listing now: an effort
/// capped since refuses the first send with no message, run or session. A thread that already
/// ran is not checked again.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_first_idle_run() {
    let s = ConnServer::new("first-run");
    s.create_idle("t1", selection(WORK, MODEL, effort("medium")))
        .await;
    // A lower cap on WORK after the selection was accepted.
    s.set_listing(vec![claude_entry(WORK, &["low"])]);
    let send = queued(message("t1", "send-1", PROMPT));
    for _ in 0..2 {
        assert_effort(&s.refused(send.clone()).await, WORK, "medium", "low");
    }
    assert_eq!(s.records("t1").await, (0, 0));
    assert_eq!(s.provider_work(), (0, 0));
    // The same send goes through once the thread's selection is corrected.
    s.send(model_set(
        "t1",
        "fix",
        selection(WORK, MODEL, effort("low")),
    ))
    .await
    .unwrap();
    s.send(send).await.unwrap();
    let run = first_run(&s.engine, "t1").await;
    assert_eq!(
        run_to_end(&s.engine, "t1", &run).await["runs"][0]["status"],
        "completed"
    );
    // A thread that already ran keeps running on its selection after a further change.
    s.set_listing(vec![claude_entry(WORK, &[])]);
    s.send(message("t1", "send-2", "again")).await.unwrap();
    assert_eq!(s.records("t1").await.1, 2);
}

/// A message's own selection is checked, on a busy thread's queue and on an idle one.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_message_with_selection() {
    let s = ConnServer::new("message");
    s.with_session("t1").await;
    let work = s.provider_work();
    for (n, target) in [
        selection(CLAUDE, MODEL, effort("max")),
        selection(CLAUDE, MODEL, object_effort("max")),
        // A selection without an instance runs on the thread's.
        json!({"model": MODEL, "options": [{"id": "effort", "value": "max"}]}),
    ]
    .into_iter()
    .enumerate()
    {
        let send = with_selection(message("t1", &format!("m-{n}"), PROMPT), target);
        for command in [send.clone(), queued(send)] {
            assert_effort(
                &s.refused(command).await,
                CLAUDE,
                "max",
                "low, medium, high, xhigh",
            );
        }
    }
    let capped = with_selection(
        message("t1", "m-work", PROMPT),
        selection(WORK, MODEL, effort("high")),
    );
    assert_effort(&s.refused(capped).await, WORK, "high", "low, medium");
    assert_eq!(s.records("t1").await, (1, 1));
    assert_eq!(s.provider_work(), work);
    s.send(with_selection(
        message("t1", "m-ok", "ok"),
        selection(CLAUDE, MODEL, effort("xhigh")),
    ))
    .await
    .unwrap();
    assert_eq!(s.records("t1").await.1, 2);
}

/// Accepted receipts replay their recorded results after the listing withdraws their choices
/// and their model; a fork reuses the accepted selection; a new command is checked against the
/// listing now.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_replay_after_capability_change() {
    let s = ConnServer::new("replay");
    let mut c = create("t1", "create-1");
    c["modelSelection"] = selection(CLAUDE, MODEL, effort("xhigh"));
    s.send(c.clone()).await.unwrap();
    let send = with_selection(
        message("t1", "send-1", "first"),
        selection(CLAUDE, MODEL, effort("xhigh")),
    );
    s.send(send.clone()).await.unwrap();
    let run = first_run(&s.engine, "t1").await;
    run_to_end(&s.engine, "t1", &run).await;
    let set = model_set(
        "t1",
        "set-1",
        selection(CLAUDE, MODEL, object_effort("xhigh")),
    );
    s.send(set.clone()).await.unwrap();
    let work = s.provider_work();

    s.set_listing(vec![claude_entry(CLAUDE, &["low"])]);
    for command in [c.clone(), send.clone(), set] {
        assert_eq!(s.send(command).await, Ok(true), "replayed");
    }
    // The model leaves the list: the receipts still replay.
    let mut without = claude_entry(CLAUDE, &["low"]);
    without["models"] = json!([]);
    s.set_listing(vec![without]);
    assert_eq!(s.send(c).await, Ok(true));
    assert_eq!(s.send(send.clone()).await, Ok(true));
    assert_eq!(s.records("t1").await, (1, 1));
    assert_eq!(first_run(&s.engine, "t1").await, run);
    assert_eq!(s.provider_work(), work);

    // A fork carries the accepted selection, not a new one.
    s.send(
        json!({"type": "thread.fork", "commandId": "fork-1", "sourceThreadId": "t1",
        "targetThreadId": "t1-fork", "sourcePoint": {"type": "run", "runId": run},
        "createdBy": "user", "creationSource": "web"}),
    )
    .await
    .unwrap();
    assert!(s.thread("t1-fork").await.is_some());

    // A new request validates against the current listing.
    let mut fresh = send;
    fresh["commandId"] = json!("send-2");
    fresh["messageId"] = json!("message:send-2");
    s.set_listing(vec![claude_entry(CLAUDE, &["low"])]);
    assert_effort(&s.refused(fresh).await, CLAUDE, "xhigh", "low");
}

/// What the hook lets through, on every path that saves a selection: omitted and blank
/// efforts, `default`, Ultrathink and Ultracode where the model has them, options other than
/// effort, models without a populated effort select, a disabled entry and another driver's
/// effort ID. An older server's `updateRequiredModels` refuses nothing.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_controls_are_left_alone() {
    let s = ConnServer::new("controls");
    let mut claude = claude_entry(CLAUDE, &["low", "medium", "xhigh", "ultrathink"]);
    claude["models"]
        .as_array_mut()
        .unwrap()
        .push(claude_model("too-new", &["low"]));
    claude["updateRequiredModels"] = json!([{"slug": "too-new", "minVersion": "9.9.9"}]);
    let mut disabled = claude_entry(WORK, &["low"]);
    disabled["enabled"] = json!(false);
    s.set_listing(vec![claude, disabled, codex_entry()]);
    let cases = [
        selection(CLAUDE, MODEL, None),
        selection(CLAUDE, MODEL, effort("  ")),
        selection(CLAUDE, MODEL, effort("default")),
        selection(CLAUDE, MODEL, effort("ultrathink")),
        selection(CLAUDE, MODEL, effort("ultracode")),
        selection(
            CLAUDE,
            MODEL,
            Some(json!([{"id": "ultracode", "value": true}])),
        ),
        selection(
            CLAUDE,
            MODEL,
            Some(json!([{"id": "thinking", "value": true}])),
        ),
        // The first `effort` entry is the one a turn reads.
        selection(
            CLAUDE,
            MODEL,
            Some(json!([{"id": "effort", "value": "medium"}, {"id": "effort", "value": "max"}])),
        ),
        selection(CLAUDE, MODEL, effort("low")),
        selection(CLAUDE, "legacy", effort("max")),
        selection(CLAUDE, "empty", effort("max")),
        selection(CLAUDE, "blank-ids", effort("max")),
        selection(CLAUDE, "toggle", effort("max")),
        selection(CLAUDE, "too-new", None),
        selection(WORK, MODEL, effort("max")),
        selection(CODEX, "gpt-6-astra", effort("max")),
    ];
    for (n, target) in cases.into_iter().enumerate() {
        let thread = format!("t-{n}");
        s.create_idle(&thread, target.clone()).await;
        s.send(model_set(&thread, &format!("set-{n}"), target.clone()))
            .await
            .unwrap_or_else(|e| panic!("{target}: {e}"));
        s.send(switch(&thread, &format!("switch-{n}"), target.clone()))
            .await
            .unwrap_or_else(|e| panic!("{target}: {e}"));
    }
    // A first idle run on an omitted effort goes through and completes.
    s.send(message("t-0", "send-0", "go")).await.unwrap();
    let run = first_run(&s.engine, "t-0").await;
    assert_eq!(
        run_to_end(&s.engine, "t-0", &run).await["runs"][0]["status"],
        "completed"
    );
}

/// A fresh choice must be on the instance's list: an unknown model, an effort the model does
/// not offer, and Ultracode, in either form, on a model a cap keeps below `xhigh`. An alias
/// names its model.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_refuses_what_is_on_no_list() {
    let s = ConnServer::new("unlisted");
    s.create_idle("t1", selection(CLAUDE, MODEL, None)).await;
    for (n, (instance, model, options, named)) in [
        (CLAUDE, "on-no-list", None, "on-no-list"),
        (CLAUDE, "on-no-list", effort("low"), "on-no-list"),
        (CLAUDE, MODEL, effort("deep-think"), "\"deep-think\""),
        (CLAUDE, MODEL, effort("ultrathink"), "\"ultrathink\""),
        (WORK, MODEL, effort("ultracode"), "\"ultracode\""),
        (
            WORK,
            MODEL,
            Some(json!([{"id": "effort", "value": "low"}, {"id": "ultracode", "value": true}])),
            "\"ultracode\"",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let target = selection(instance, model, options);
        let mut fresh = create(&format!("t-{n}"), &format!("create-{n}"));
        fresh["modelSelection"] = target.clone();
        for command in [
            fresh,
            model_set("t1", &format!("set-{n}"), target.clone()),
            with_selection(message("t1", &format!("send-{n}"), PROMPT), target),
        ] {
            let refusal = s.refused(command).await;
            assert_bounded(&refusal);
            assert!(refusal.contains(named), "{named}: {refusal}");
            assert!(refusal.contains("Choose one of: "), "{refusal}");
        }
        assert!(s.thread(&format!("t-{n}")).await.is_none());
    }
    assert_eq!(s.provider_work(), (0, 0));

    // Before the CLI has reported, the entry's own models run and an unknown one is refused.
    let mut pending = claude_entry(CLAUDE, &["low"]);
    pending["status"] = json!("warning");
    s.set_listing(vec![pending]);
    s.create_idle("t-pending", selection(CLAUDE, MODEL, effort("low")))
        .await;
    let mut typo = create("t-typo", "create-typo");
    typo["modelSelection"] = selection(CLAUDE, "on-no-list", None);
    let refusal = s.refused(typo).await;
    assert_bounded(&refusal);
    assert!(refusal.contains("once the provider is ready"), "{refusal}");
    assert!(s.thread("t-typo").await.is_none());
    let mut aliased = claude_entry(CLAUDE, &["low"]);
    aliased["models"][0]["aliases"] = json!(["best"]);
    s.set_listing(vec![aliased]);
    s.create_idle("t-alias", selection(CLAUDE, "Best", None))
        .await;
    assert!(
        s.refused(model_set(
            "t-alias",
            "set-alias",
            selection(CLAUDE, "Best", effort("max")),
        ))
        .await
        .contains("\"max\"")
    );
}

/// A model that lists no efforts (one only the Hub names, without levels) runs no fresh
/// Ultracode, and nothing above the cap in Claude's settings. A thread that ran and names its
/// own Ultracode again keeps it.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_needs_xhigh_for_ultracode_without_an_effort_list() {
    let s = ConnServer::new("no-list");
    let toggle = || Some(json!([{"id": "ultracode", "value": true}]));
    let entry = |cap: Option<&str>| {
        let mut entry = claude_entry(CLAUDE, &["low"]);
        if let Some(cap) = cap {
            entry["models"][1]["maxEffortLevel"] = json!(cap);
        }
        vec![entry]
    };
    // `ran` took Ultracode while its model listed `xhigh`.
    let mut listed = claude_entry(CLAUDE, &["low"]);
    listed["models"][1] = claude_model("legacy", &["xhigh"]);
    s.set_listing(vec![listed]);
    s.create_idle("ran", selection(CLAUDE, "legacy", toggle()))
        .await;
    s.send(message("ran", "ran-1", "first")).await.unwrap();
    let run = first_run(&s.engine, "ran").await;
    run_to_end(&s.engine, "ran", &run).await;

    s.set_listing(entry(None));
    let attempt = |n: &str, options| {
        let mut c = create(&format!("t-{n}"), &format!("create-{n}"));
        c["modelSelection"] = selection(CLAUDE, "legacy", options);
        c
    };
    for (n, options) in [("level", effort("ultracode")), ("toggle", toggle())] {
        let refusal = s.refused(attempt(n, options)).await;
        assert!(refusal.contains("\"ultracode\""), "{refusal}");
    }
    s.send(attempt("max", effort("max"))).await.unwrap();
    let again = |n: &str| {
        with_selection(
            message("ran", n, "again"),
            selection(CLAUDE, "legacy", toggle()),
        )
    };
    s.send(again("ran-2")).await.unwrap();

    s.set_listing(entry(Some("medium")));
    for (n, options) in [("capped", effort("max")), ("capped-ultra", toggle())] {
        let refusal = s.refused(attempt(n, options)).await;
        assert!(refusal.contains("up to medium"), "{refusal}");
    }
    s.send(attempt("within", effort("medium"))).await.unwrap();
    assert!(s.refused(again("ran-3")).await.contains("up to medium"));
}

/// Ultrathink and Fast Mode run only where the model offers them: on create, launch, configure
/// and a message, nothing is saved and nothing reaches the provider. A thread that already runs
/// a mode keeps it, also once its model is on no list, and offered modes pass.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_needs_offered_modes() {
    let s = ConnServer::new("modes");
    let fast = || Some(json!([{"id": "fastMode", "value": true}]));
    let offering = |model: Value| {
        let mut entry = claude_entry(CLAUDE, &["low"]);
        entry["models"][1] = model;
        vec![entry]
    };
    let mut full = claude_model("legacy", &["low", "xhigh", "ultrathink"]);
    let descriptors = full["capabilities"]["optionDescriptors"].as_array_mut();
    descriptors
        .unwrap()
        .push(json!({"id": "fastMode", "type": "boolean", "label": "Fast Mode"}));
    s.set_listing(offering(full));
    for (thread, options) in [("ran-think", effort("ultrathink")), ("ran-fast", fast())] {
        s.create_idle(thread, selection(CLAUDE, "legacy", options))
            .await;
        s.send(message(thread, &format!("{thread}-1"), "first"))
            .await
            .unwrap();
        let run = first_run(&s.engine, thread).await;
        run_to_end(&s.engine, thread, &run).await;
    }

    // Only the Hub names the model now, without levels.
    let bare =
        json!({"slug": "legacy", "name": "legacy", "capabilities": {"optionDescriptors": []}});
    s.set_listing(offering(bare.clone()));
    s.create_idle("idle", selection(CLAUDE, "legacy", None))
        .await;
    let work = s.provider_work();
    for (n, (options, named)) in [(effort("ultrathink"), "ultrathink"), (fast(), "fastMode")]
        .into_iter()
        .enumerate()
    {
        let target = selection(CLAUDE, "legacy", options);
        let mut launch = launch_input(&format!("launch-{n}"), &format!("t-launch-{n}"), PROMPT);
        launch["modelSelection"] = target.clone();
        match s.engine.launch_thread(launch).await {
            Err(EngineError::Rejected(error)) => {
                assert!(
                    error["message"].as_str().unwrap().contains(named),
                    "{error}"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        let mut fresh = create(&format!("t-{n}"), &format!("create-{n}"));
        fresh["modelSelection"] = target.clone();
        for command in [
            fresh,
            model_set("idle", &format!("set-{n}"), target.clone()),
            with_selection(message("idle", &format!("send-{n}"), PROMPT), target),
        ] {
            let refusal = s.refused(command).await;
            assert_bounded(&refusal);
            assert!(refusal.contains(named), "{refusal}");
        }
    }
    assert_eq!(s.provider_work(), work);
    // Off is no mode.
    let off = Some(json!([{"id": "fastMode", "value": false}]));
    s.create_idle("t-off", selection(CLAUDE, "legacy", off))
        .await;
    for (thread, own, other) in [
        ("ran-think", effort("ultrathink"), fast()),
        ("ran-fast", fast(), effort("ultrathink")),
    ] {
        let send = |n: &str, options| {
            with_selection(
                message(thread, &format!("{thread}-{n}"), "again"),
                selection(CLAUDE, "legacy", options),
            )
        };
        s.send(send("2", own.clone())).await.unwrap();
        s.refused(send("3", other.clone())).await;
        // The row leaves the list altogether: the same, on a message and on a model change. An
        // ordinary effort is Claude Code's to judge.
        let mut gone = claude_entry(CLAUDE, &["low"]);
        gone["models"].as_array_mut().unwrap().remove(1);
        s.set_listing(vec![gone]);
        let set = |n: &str, options| {
            let target = selection(CLAUDE, "legacy", options);
            model_set(thread, &format!("{thread}-set-{n}"), target)
        };
        for (n, mode) in [other, effort("ultracode")].into_iter().enumerate() {
            s.refused(send(&format!("gone-{n}"), mode.clone())).await;
            s.refused(set(&format!("gone-{n}"), mode)).await;
        }
        s.send(send("4", own.clone())).await.unwrap();
        s.send(set("own", own)).await.unwrap();
        s.send(set("effort", effort("high"))).await.unwrap();
        s.set_listing(offering(bare.clone()));
    }
}

/// A delegated task's child is a fresh thread: a typo and an effort the model does not offer are
/// refused before the child exists, shared or in a worktree, and an accepted request replays
/// after its model left the list.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_checks_a_delegated_task() {
    let s = ConnServer::new("delegate");
    s.create_idle("t1", selection(CLAUDE, MODEL, None)).await;
    s.send(message("t1", "first", "hang")).await.unwrap();
    let mut parent = s
        .engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    let running = |p: &Value| p["runs"][0]["status"] == "running";
    let first = next(&mut parent).await;
    if !running(&first["projection"]) {
        until_provider_turn(&mut parent).await;
    }
    let task = |id: &str, target: Value| {
        let mut c = delegate(id, "work", None);
        c["modelSelection"] = target;
        c
    };
    let child = |id: &str| crate::families::child_thread_id(id);
    for (id, target, named) in [
        ("typo", selection(CLAUDE, "on-no-list", None), "on-no-list"),
        ("effort", selection(CLAUDE, MODEL, effort("max")), "\"max\""),
    ] {
        let mut isolated = task(&format!("{id}-tree"), target.clone());
        isolated["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "HEAD"});
        for command in [task(id, target), isolated] {
            let refusal = s.refused(command.clone()).await;
            assert!(refusal.contains(named), "{refusal}");
            let id = command["commandId"].as_str().unwrap();
            assert!(s.thread(&child(id)).await.is_none(), "{id}");
        }
    }
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 0);
    let accepted = task("ok", selection(CLAUDE, MODEL, effort("low")));
    assert_eq!(s.send(accepted.clone()).await, Ok(false));
    assert!(s.thread(&child("ok")).await.is_some());
    let mut without = claude_entry(CLAUDE, &["low"]);
    without["models"] = json!([]);
    s.set_listing(vec![without]);
    assert_eq!(s.send(accepted).await, Ok(true), "replayed");
}

/// Parity with MCP's Claude refusals and #324's public refusal shape. Since 2E-23 MCP words
/// the hook's own refusal: its launch and configure texts start with the sentence the hook
/// gives, then add the tool's hints.
/// The public `dispatch` error of a Claude refusal has the same fields as a Codex one.
#[tokio::test(flavor = "current_thread")]
async fn claude_selection_matches_mcp_refusals() {
    let s = ConnServer::new("parity");
    s.create_idle("t1", selection(CLAUDE, MODEL, None)).await;
    let effort_refusal = s
        .refused(model_set(
            "t1",
            "set-1",
            selection(CLAUDE, MODEL, effort("max")),
        ))
        .await;
    // As `idle_configure`'s `assert_claude_refusal` in `conn-mcp` reads it.
    let mcp_effort = format!(
        "Model {MODEL} on Claude instance {CLAUDE} does not support effort \"max\". Choose one \
         of: low, medium, high, xhigh. orchestrator_capabilities lists each model's current \
         options."
    );
    assert!(mcp_effort.starts_with(&effort_refusal), "{effort_refusal}");

    // The public error shape: the same fields and tag as #324's Codex refusal.
    let public = |command: Value| {
        let engine = &s.engine;
        async move {
            match engine.dispatch(from_json(command).unwrap()).await {
                Err(EngineError::Rejected(error)) => to_json(&error),
                _ => panic!("expected a refusal"),
            }
        }
    };
    let claude = public(model_set(
        "t1",
        "set-3",
        selection(CLAUDE, MODEL, effort("max")),
    ))
    .await;
    s.create_idle("t2", selection(CODEX, "gpt-6-astra", None))
        .await;
    let codex = public(model_set(
        "t2",
        "set-4",
        selection(
            CODEX,
            "gpt-6-astra",
            Some(json!([{"id": "reasoningEffort", "value": "high"}])),
        ),
    ))
    .await;
    let keys = |v: &Value| {
        let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(keys(&claude), keys(&codex), "{claude} / {codex}");
    assert_eq!(claude["_tag"], codex["_tag"], "{claude} / {codex}");
    assert_eq!(claude["detail"], effort_refusal.as_str());
    assert!(
        codex["detail"]
            .as_str()
            .unwrap()
            .contains("does not support reasoningEffort"),
        "{codex}"
    );
    assert_eq!(s.provider_work(), (0, 0));
}

/// The refusal stays within the public bound when the names are long or multiline.
#[test]
fn claude_selection_refusal_is_bounded() {
    let long = format!("x\n{}", "€".repeat(400));
    let entry = claude_entry(&long, &["low"]);
    let refusal =
        crate::commands::check_selection(&[entry], &selection(&long, MODEL, effort("max")))
            .unwrap_err();
    assert_eq!(refusal.kind, crate::SelectionRefusalKind::Effort);
    let message = refusal.message;
    assert!(message.len() <= 512, "{}", message.len());
    assert!(!message.chars().any(char::is_control), "{message}");
    assert!(message.contains("Claude instance x "), "{message}");
}
