//! The provider admission hook for Codex (Phase 2E-4): one check in the engine's dispatch
//! refuses a Codex selection whose `reasoningEffort` the selected model does not list now, on
//! every command path that starts work with a target selection or saves one. A refusal names
//! the model, the refused value and the allowed choices, never the prompt. It leaves no thread
//! row, worktree, session, message or run, and dispatches nothing to the provider. An accepted
//! command's receipt still replays after the listing changes.
//!
//! One file per provider: Claude's matrix goes beside it in 2E-21, the ACP providers' in 2E-22.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::engine::DispatchError;

/// The default Codex instance (B in the removed-instance case).
const CODEX: &str = "codex";
/// A custom Codex instance with its own ID (A in the removed-instance case).
const WORK: &str = "codex-work";
const MODEL: &str = "gpt-6-astra";
/// Text that a refusal must never repeat.
const PROMPT: &str = "private prompt text 7f3a";

/// The listing entry of a Codex instance whose one model offers `efforts`.
fn codex_entry(instance: &str, efforts: &[&str]) -> Value {
    let options: Vec<Value> = efforts.iter().map(|e| json!({"id": e})).collect();
    json!({
        "instanceId": instance, "driver": "codex", "enabled": true, "status": "ready",
        "models": [{"slug": MODEL, "name": "Astra", "capabilities": {"optionDescriptors": [
            {"id": "reasoningEffort", "type": "select", "label": "Reasoning", "options": options}
        ]}}],
    })
}

/// A selection on `instance` with `options` as given (array, object form or absent).
fn selection(instance: &str, options: Option<Value>) -> Value {
    let mut s = json!({"instanceId": instance, "model": MODEL});
    if let Some(options) = options {
        s["options"] = options;
    }
    s
}

fn effort(value: &str) -> Option<Value> {
    Some(json!([{"id": "reasoningEffort", "value": value}]))
}

/// MCP's object form, which the engine normalizes to the array (`40c09888`).
fn object_effort(value: &str) -> Option<Value> {
    Some(json!({"reasoningEffort": value}))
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

/// Two Codex instances: `codex` offers low, medium and high; `codex-work` low and medium.
struct ConnServer {
    _db: TempDb,
    engine: SqliteEngine,
    host: Arc<SelectionHost>,
    codex: Arc<FakeProvider>,
    work: Arc<FakeProvider>,
}

impl ConnServer {
    fn new(name: &str) -> Self {
        let db = TempDb::new(&format!("codex-selection-{name}"));
        let host = Arc::new(SelectionHost::default());
        *host.listing.lock().unwrap() = vec![
            codex_entry(CODEX, &["low", "medium", "high"]),
            codex_entry(WORK, &["low", "medium"]),
        ];
        let codex = Arc::new(FakeProvider::new(CODEX).with_driver("codex"));
        let work = Arc::new(FakeProvider::new(WORK).with_driver("codex"));
        let mut config = EngineConfig::new(db.path());
        config.home = Some(db.0.join("home"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.providers = vec![codex.clone(), work.clone()];
        config.host = Some(host.clone());
        Self {
            engine: SqliteEngine::open(config).unwrap(),
            _db: db,
            host,
            codex,
            work,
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

    /// Provider turns started and sessions opened, on both instances.
    fn provider_work(&self) -> (usize, usize) {
        let starts = |p: &FakeProvider| {
            p.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.starts_with("start"))
                .count()
        };
        (
            starts(&self.codex) + starts(&self.work),
            self.codex.sessions.load(Ordering::SeqCst) + self.work.sessions.load(Ordering::SeqCst),
        )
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

    /// Creates `thread` on `codex` and runs one turn, so it holds a provider session.
    async fn with_session(&self, thread: &str) -> String {
        self.create_idle(thread, selection(CODEX, None)).await;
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

/// The first queued send's command ID, derived from the launch's request ID as the task relay
/// derives it (the launch's own receipt holds the bare ID).
fn first_send_id(key: &str) -> String {
    format!("{key}:first-send")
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

/// A refusal names the instance, the model, the refused value and the allowed choices, is one
/// line within the public 512-byte bound, and never holds the prompt.
fn assert_names(refusal: &str, instance: &str, rejected: &str, allowed: &str) {
    for part in [
        instance,
        MODEL,
        "reasoningEffort",
        &format!("\"{rejected}\""),
        allowed,
    ] {
        assert!(refusal.contains(part), "{part} missing: {refusal}");
    }
    assert!(!refusal.contains(PROMPT), "{refusal}");
    assert!(refusal.len() <= 512, "{refusal}");
    assert!(!refusal.chars().any(char::is_control), "{refusal}");
}

/// Thread create, as a direct `thread.create` with a first message and as a worktree launch:
/// a refused effort leaves no thread row, worktree, session or provider turn.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_thread_create() {
    let s = ConnServer::new("create");
    // Direct create with a first message, explicit array effort.
    let mut c = create("t-create", "create-1");
    c["modelSelection"] = selection(CODEX, effort("xhigh"));
    c["initialMessage"] = json!({"messageId": "m-1", "text": PROMPT, "attachments": []});
    let refusal = s.refused(c.clone()).await;
    assert_names(&refusal, CODEX, "xhigh", "low, medium, high");
    assert!(s.thread("t-create").await.is_none());
    // Normalized object-form effort on the custom instance.
    let mut object = c.clone();
    object["modelSelection"] = selection(WORK, object_effort("high"));
    assert_names(&s.refused(object).await, WORK, "high", "low, medium");
    assert!(s.thread("t-create").await.is_none());
    // The first message's own selection is checked too.
    let mut inner = c.clone();
    inner["modelSelection"] = selection(CODEX, None);
    inner["initialMessage"]["modelSelection"] = selection(CODEX, effort("ultra"));
    assert_names(&s.refused(inner).await, CODEX, "ultra", "low, medium, high");
    assert!(s.thread("t-create").await.is_none());

    // A worktree launch is refused before its worktree is made.
    let mut launch = launch_input("launch-1", "t-launch", PROMPT);
    launch["modelSelection"] = selection(WORK, effort("high"));
    launch["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    let refusal = launch_refusal(s.engine.launch_thread(launch.clone()).await);
    assert_names(&refusal, WORK, "high", "low, medium");
    assert!(s.thread("t-launch").await.is_none());
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 0);
    assert_eq!(s.host.discarded.load(Ordering::SeqCst), 0);
    assert_eq!(s.provider_work(), (0, 0));

    // Accepted: omitted effort, a listed array effort, a listed object-form effort.
    c["modelSelection"] = selection(CODEX, None);
    s.send(c.clone()).await.unwrap();
    let run = first_run(&s.engine, "t-create").await;
    run_to_end(&s.engine, "t-create", &run).await;
    let mut listed = create("t-listed", "create-2");
    listed["modelSelection"] = selection(CODEX, effort("high"));
    s.send(listed).await.unwrap();
    let mut obj = create("t-object", "create-3");
    obj["modelSelection"] = selection(WORK, object_effort(" medium "));
    s.send(obj).await.unwrap();
    assert_eq!(
        s.thread("t-object").await.unwrap()["modelSelection"],
        selection(WORK, effort("medium"))
    );
    launch["modelSelection"] = selection(WORK, effort("medium"));
    s.engine.launch_thread(launch).await.unwrap();
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 1);
}

/// `provider.switch` to a selection whose effort the target model does not list is refused and
/// leaves the thread on its instance with its session.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_provider_switch() {
    let s = ConnServer::new("switch");
    s.with_session("t1").await;
    let before = s.thread("t1").await.unwrap();
    let closed = s.codex.closed.load(Ordering::SeqCst);
    for target in [
        selection(WORK, effort("high")),
        selection(WORK, object_effort("high")),
    ] {
        let refusal = s.refused(switch("t1", "switch-1", target)).await;
        assert_names(&refusal, WORK, "high", "low, medium");
    }
    let after = s.thread("t1").await.unwrap();
    assert_eq!(after["providerInstanceId"], CODEX);
    assert_eq!(after["modelSelection"], before["modelSelection"]);
    assert_eq!(s.codex.closed.load(Ordering::SeqCst), closed);
    assert_eq!(s.work.sessions.load(Ordering::SeqCst), 0);
    // The same command ID goes through once corrected: a refusal is not recorded.
    s.send(switch("t1", "switch-1", selection(WORK, effort("medium"))))
        .await
        .unwrap();
    assert_eq!(s.thread("t1").await.unwrap()["providerInstanceId"], WORK);
}

/// `thread.model-selection.set` on a thread with a live provider session: a refused effort is
/// not applied to the session and does not change the thread.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_set_with_session() {
    let s = ConnServer::new("set-session");
    s.with_session("t1").await;
    assert_eq!(s.codex.sessions.load(Ordering::SeqCst), 1);
    let saved = s.thread("t1").await.unwrap()["modelSelection"].clone();
    for (n, target) in [
        selection(CODEX, effort("xhigh")),
        selection(CODEX, object_effort("xhigh")),
    ]
    .into_iter()
    .enumerate()
    {
        let refusal = s
            .refused(model_set("t1", &format!("set-{n}"), target))
            .await;
        assert_names(&refusal, CODEX, "xhigh", "low, medium, high");
    }
    assert_eq!(s.thread("t1").await.unwrap()["modelSelection"], saved);
    assert!(s.codex.applied_selections.lock().unwrap().is_empty());
    assert_eq!(s.codex.closed.load(Ordering::SeqCst), 0);
    // A model change to another instance is a switch: the target's choices apply.
    let refusal = s
        .refused(model_set("t1", "set-work", selection(WORK, effort("high"))))
        .await;
    assert_names(&refusal, WORK, "high", "low, medium");
    s.send(model_set("t1", "set-0", selection(CODEX, effort("high"))))
        .await
        .unwrap();
    assert_eq!(
        s.thread("t1").await.unwrap()["modelSelection"],
        selection(CODEX, effort("high"))
    );
}

/// `thread.model-selection.set` on an idle thread with no session: explicit, object-form and
/// omitted efforts, through the engine's public dispatch too.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_set_without_session() {
    let s = ConnServer::new("set-idle");
    s.create_idle("t1", selection(WORK, None)).await;
    let refusal = s
        .refused(model_set(
            "t1",
            "set-1",
            selection(WORK, object_effort("high")),
        ))
        .await;
    assert_names(&refusal, WORK, "high", "low, medium");
    // The public contract path reaches the same hook.
    let public = s
        .engine
        .dispatch(from_json(model_set("t1", "set-2", selection(WORK, effort("high")))).unwrap())
        .await;
    let Err(EngineError::Rejected(error)) = public else {
        panic!("expected a refusal");
    };
    assert_names(
        to_json(&error)["detail"].as_str().unwrap(),
        WORK,
        "high",
        "low, medium",
    );
    assert_eq!(
        s.thread("t1").await.unwrap()["modelSelection"],
        selection(WORK, None)
    );
    assert_eq!(s.provider_work(), (0, 0));
    s.send(model_set(
        "t1",
        "set-3",
        selection(WORK, object_effort("low")),
    ))
    .await
    .unwrap();
    s.send(model_set("t1", "set-4", selection(WORK, None)))
        .await
        .unwrap();
    assert_eq!(
        s.thread("t1").await.unwrap()["modelSelection"],
        selection(WORK, None)
    );
}

/// An idle thread's first run checks its saved selection against the listing now: a choice
/// accepted earlier and withdrawn since refuses the first send, with no message, run or
/// session. A later run of a thread that already ran is not checked again.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_first_idle_run() {
    let s = ConnServer::new("first-run");
    s.create_idle("t1", selection(CODEX, effort("high"))).await;
    // The capability changes after the selection was accepted.
    s.set_listing(vec![
        codex_entry(CODEX, &["low", "medium"]),
        codex_entry(WORK, &["low", "medium"]),
    ]);
    let send = queued(message("t1", "send-1", PROMPT));
    for _ in 0..2 {
        assert_names(&s.refused(send.clone()).await, CODEX, "high", "low, medium");
    }
    assert_eq!(s.records("t1").await, (0, 0));
    assert_eq!(s.provider_work(), (0, 0));
    // The same send goes through once the thread's selection is corrected.
    s.send(model_set("t1", "fix", selection(CODEX, effort("medium"))))
        .await
        .unwrap();
    s.send(send).await.unwrap();
    let run = first_run(&s.engine, "t1").await;
    assert_eq!(
        run_to_end(&s.engine, "t1", &run).await["runs"][0]["status"],
        "completed"
    );
    // A thread created before the change, which already ran, keeps running on its selection.
    s.set_listing(vec![codex_entry(CODEX, &["low"])]);
    s.send(message("t1", "send-2", "again")).await.unwrap();
    assert_eq!(s.records("t1").await.1, 2);
}

/// A message's own selection is checked, on a busy thread's queue and on an idle one.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_message_with_selection() {
    let s = ConnServer::new("message");
    s.with_session("t1").await;
    let (starts, sessions) = s.provider_work();
    for (n, target) in [
        selection(CODEX, effort("max")),
        selection(CODEX, object_effort("max")),
        // A selection without an instance runs on the thread's.
        json!({"model": MODEL, "options": [{"id": "reasoningEffort", "value": "max"}]}),
    ]
    .into_iter()
    .enumerate()
    {
        let send = with_selection(message("t1", &format!("m-{n}"), PROMPT), target);
        assert_names(
            &s.refused(send.clone()).await,
            CODEX,
            "max",
            "low, medium, high",
        );
        assert_names(
            &s.refused(queued(send)).await,
            CODEX,
            "max",
            "low, medium, high",
        );
    }
    assert_eq!(s.records("t1").await, (1, 1));
    assert_eq!(s.provider_work(), (starts, sessions));
    // To another instance: that instance's choices apply.
    let send = with_selection(
        message("t1", "m-work", PROMPT),
        selection(WORK, effort("high")),
    );
    assert_names(&s.refused(send).await, WORK, "high", "low, medium");
    assert_eq!(s.records("t1").await, (1, 1));
    // Accepted: a listed effort and an omitted one.
    s.send(with_selection(
        message("t1", "m-ok", "ok"),
        selection(CODEX, effort("low")),
    ))
    .await
    .unwrap();
    assert_eq!(s.records("t1").await.1, 2);
}

/// An accepted command's receipt replays its recorded result after the listing withdraws its
/// choice; a new command under a new ID is checked against the listing now.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_replay_after_capability_change() {
    let s = ConnServer::new("replay");
    let mut c = create("t1", "create-1");
    c["modelSelection"] = selection(CODEX, effort("high"));
    s.send(c.clone()).await.unwrap();
    let send = with_selection(
        message("t1", "send-1", "first"),
        selection(CODEX, effort("high")),
    );
    s.send(send.clone()).await.unwrap();
    let run = first_run(&s.engine, "t1").await;
    run_to_end(&s.engine, "t1", &run).await;
    let set = model_set("t1", "set-1", selection(CODEX, object_effort("high")));
    s.send(set.clone()).await.unwrap();
    let work = s.provider_work();

    s.set_listing(vec![codex_entry(CODEX, &["low"])]);
    for command in [c, send.clone(), set] {
        assert_eq!(s.send(command).await, Ok(true), "replayed");
    }
    assert_eq!(s.records("t1").await, (1, 1));
    assert_eq!(first_run(&s.engine, "t1").await, run);
    assert_eq!(s.provider_work(), work);
    // A new request validates against the current list.
    let mut fresh = send;
    fresh["commandId"] = json!("send-2");
    fresh["messageId"] = json!("message:send-2");
    assert_names(&s.refused(fresh).await, CODEX, "high", "low");
}

/// A Codex model the instance does not list is refused, on a fresh thread and as a new choice.
/// An instance the listing does not name or does not enable is left to the dispatch admission.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_refuses_an_unlisted_model() {
    let s = ConnServer::new("unlisted");
    s.set_listing(vec![codex_entry(CODEX, &["low"])]);
    let mut other = selection(CODEX, None);
    other["model"] = json!("on-no-list");
    let mut fresh = create("t1", "create-1");
    fresh["modelSelection"] = other.clone();
    let refusal = s.refused(fresh).await;
    assert_eq!(
        refusal,
        format!(
            "Model on-no-list is not listed on Codex instance {CODEX}. Choose one of: {MODEL}."
        )
    );
    assert!(s.thread("t1").await.is_none());
    s.create_idle("t2", selection(WORK, effort("high"))).await;
    assert_eq!(s.refused(model_set("t2", "set-1", other)).await, refusal);
    assert_eq!(s.provider_work(), (0, 0));
    // `model/list` timed out: what the Hub names runs, and the refusal says the list is short.
    let mut pending = codex_entry(CODEX, &["low"]);
    pending["status"] = json!("warning");
    s.set_listing(vec![pending]);
    let mut fresh = create("t4", "create-4");
    fresh["modelSelection"] = json!({"instanceId": CODEX, "model": "on-no-list"});
    let refusal = s.refused(fresh).await;
    assert!(refusal.contains("once the provider is ready"), "{refusal}");
    s.create_idle("t5", selection(CODEX, effort("low"))).await;
    let mut disabled = codex_entry(CODEX, &["low"]);
    disabled["enabled"] = json!(false);
    s.set_listing(vec![disabled]);
    s.create_idle("third", selection(CODEX, effort("high")))
        .await;
}

/// A Cyber Access program is a fresh choice only on a model that offers it. A thread that ran
/// with one keeps it once its model left Codex's report, listed by the Hub or by nobody, and
/// cannot pick another there.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_needs_an_offered_cyber_program() {
    let s = ConnServer::new("cyber");
    let program = |value: &str| {
        let options = json!([{"id": "cyberAccessProgram", "value": value}]);
        selection(CODEX, Some(options))
    };
    let mut offering = codex_entry(CODEX, &["low"]);
    offering["models"][0]["capabilities"]["optionDescriptors"]
        .as_array_mut()
        .unwrap()
        .push(
            json!({"id": "cyberAccessProgram", "type": "select", "label": "Cyber Access",
                "options": [{"id": "standard"}, {"id": "daybreakBlue"}]}),
        );
    s.set_listing(vec![offering]);
    s.create_idle("ran", program("standard")).await;
    s.send(message("ran", "first", "first")).await.unwrap();
    let run = first_run(&s.engine, "ran").await;
    run_to_end(&s.engine, "ran", &run).await;
    s.create_idle("idle", selection(CODEX, None)).await;

    let hub_only = codex_entry(CODEX, &["low"]);
    let mut gone = codex_entry(CODEX, &["low"]);
    gone["models"][0]["slug"] = json!("gpt-7");
    for (n, listing) in [hub_only, gone].into_iter().enumerate() {
        s.set_listing(vec![listing]);
        s.send(model_set("ran", &format!("keep-{n}"), program("standard")))
            .await
            .unwrap();
        let other = model_set("ran", &format!("other-{n}"), program("daybreakBlue"));
        let refusal = s.refused(other).await;
        assert!(refusal.contains("cyberAccessProgram"), "{refusal}");
        assert!(refusal.contains("daybreakBlue"), "{refusal}");
        s.refused(model_set("idle", &format!("new-{n}"), program("standard")))
            .await;
    }
}

/// Thread `t-a` launched idle on custom instance A (`codex-work`) while B (`codex`) stays
/// available. A then leaves the listing and loses its project admission: the repeated first
/// queued send under the launch's request ID is refused naming A and the project, with no
/// run, session or message. Configured on B, the identical send completes one run on B, and
/// its replay returns the same thread, message and run with no extra work.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_removed_instance_recovery() {
    let s = ConnServer::new("removed");
    let key = "task-first-prompt";
    let mut launch = without_message(launch_input(key, "t-a", PROMPT));
    launch["modelSelection"] = selection(WORK, effort("medium"));
    let launched = s.engine.launch_thread(launch).await.unwrap();
    assert!(launched["runId"].is_null(), "{launched}");
    assert_eq!(s.records("t-a").await, (0, 0));

    s.set_listing(vec![codex_entry(CODEX, &["low", "medium", "high"])]);
    s.host.disabled.lock().unwrap().insert(WORK.to_owned());
    let send = queued(message("t-a", &first_send_id(key), PROMPT));
    let first = s.refused(send.clone()).await;
    assert!(first.contains(WORK), "{first}");
    assert!(first.contains(&project_id()), "{first}");
    assert!(!first.contains(PROMPT), "{first}");
    assert_eq!(s.refused(send.clone()).await, first);
    assert_eq!(s.records("t-a").await, (0, 0));
    assert_eq!(s.provider_work(), (0, 0));

    // The caller explicitly configures B, then retries the identical send.
    s.send(model_set(
        "t-a",
        "configure-b",
        selection(CODEX, effort("high")),
    ))
    .await
    .unwrap();
    assert_eq!(s.send(send.clone()).await, Ok(false));
    let p = projection(&s.engine, "t-a").await;
    let run = p["runs"][0]["id"].as_str().unwrap().to_owned();
    let ended = &run_to_end(&s.engine, "t-a", &run).await["runs"][0];
    assert_eq!(ended["status"], "completed");
    assert_eq!(ended["providerInstanceId"], CODEX);
    assert_eq!(s.codex.sessions.load(Ordering::SeqCst), 1);
    assert_eq!(s.work.sessions.load(Ordering::SeqCst), 0);
    let work = s.provider_work();
    let message_id = p["messages"][0]["id"].clone();

    // The replay: same thread, message and run, and no extra work.
    assert_eq!(s.send(send).await, Ok(true));
    let p = projection(&s.engine, "t-a").await;
    assert_eq!(record_count(&p, "runs"), 1);
    assert_eq!(p["runs"][0]["id"], run.as_str());
    assert_eq!(user_messages(&p), 1);
    assert_eq!(p["messages"][0]["id"], message_id);
    assert_eq!(s.provider_work(), work);
}

/// The control: A is absent from the listing but the host still admits it. The hook has
/// nothing to check, so the first send runs on A.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_removed_from_listing_but_admitted() {
    let s = ConnServer::new("removed-admitted");
    let key = "task-first-prompt";
    let mut launch = without_message(launch_input(key, "t-a", PROMPT));
    launch["modelSelection"] = selection(WORK, effort("medium"));
    s.engine.launch_thread(launch).await.unwrap();
    s.set_listing(vec![codex_entry(CODEX, &["low", "medium", "high"])]);
    s.send(queued(message("t-a", &first_send_id(key), PROMPT)))
        .await
        .unwrap();
    let run = first_run(&s.engine, "t-a").await;
    let ended = &run_to_end(&s.engine, "t-a", &run).await["runs"][0];
    assert_eq!(ended["status"], "completed");
    assert_eq!(ended["providerInstanceId"], WORK);
    assert_eq!(s.work.sessions.load(Ordering::SeqCst), 1);
    assert_eq!(s.codex.sessions.load(Ordering::SeqCst), 0);
}

/// The refusal stays within the public bound when the caller's names are long or multiline.
#[test]
fn codex_selection_refusal_is_bounded() {
    let listing = vec![codex_entry(CODEX, &["low"])];
    let mut long = selection(CODEX, None);
    long["options"] =
        json!([{"id": "reasoningEffort", "value": format!("x\n{}", "€".repeat(400))}]);
    let refusal = crate::commands::check_selection(&listing, &long)
        .unwrap_err()
        .message;
    assert!(refusal.len() <= 512, "{}", refusal.len());
    assert!(!refusal.chars().any(char::is_control), "{refusal}");
    assert!(
        refusal.contains(CODEX) && refusal.contains(MODEL),
        "{refusal}"
    );
}

/// The public dispatch and launch name the hook's refusal in their error's `cause`, with the
/// refused part, so `/mcp` can word it without checking the selection again. Any other refusal
/// has no such cause.
#[tokio::test(flavor = "current_thread")]
async fn codex_selection_refusal_names_its_cause() {
    let s = ConnServer::new("cause");
    let mut c = create("t-cause", "cause-1");
    c["modelSelection"] = selection(CODEX, effort("xhigh"));
    let error = match s.engine.dispatch(from_json(c).unwrap()).await {
        Err(EngineError::Rejected(error)) => conn_contract::to_json(&error),
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert_eq!(
        error["cause"],
        json!({"_tag": crate::SELECTION_REFUSED_ERROR, "refusal": "effort"}),
        "{error}"
    );
    assert_names(
        error["message"].as_str().unwrap(),
        CODEX,
        "xhigh",
        "low, medium, high",
    );

    let mut launch = launch_input("cause-launch", "t-cause-launch", PROMPT);
    launch["modelSelection"] = selection(WORK, effort("high"));
    let error = match s.engine.launch_thread(launch).await {
        Err(EngineError::Rejected(error)) => error,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert_eq!(error["_tag"], "OrchestrationV2ThreadLaunchError");
    assert_eq!(
        error["cause"],
        json!({"_tag": crate::SELECTION_REFUSED_ERROR, "refusal": "effort"}),
        "{error}"
    );
    assert_names(
        error["message"].as_str().unwrap(),
        WORK,
        "high",
        "low, medium",
    );

    // A refusal for another reason carries no selection cause.
    let mut other = launch_input("cause-other", "t-cause-other", PROMPT);
    other["projectId"] = json!("no-such-project");
    let error = match s.engine.launch_thread(other).await {
        Err(EngineError::Rejected(error)) => error,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(error.get("cause").is_none(), "{error}");
}

#[tokio::test]
async fn model_family_freezes_create_turn_and_replay_before_admission() {
    let conn_server = ConnServer::new("family");
    let listing = |slug: &str| {
        let mut entry = codex_entry(WORK, &["high"]);
        entry["models"][0]["slug"] = json!(slug);
        entry["models"][0]["capabilities"]["family"] = json!({"key":"astra","label":"Astra"});
        entry["modelFamilies"] = json!(["astra"]);
        vec![entry]
    };
    conn_server.set_listing(listing("gpt-6.3-astra"));
    let family = json!({"instanceId":WORK,"model":"astra","options":{"reasoningEffort":"high"}});
    let create = with_selection(create("family", "family-create"), family.clone());
    assert!(!conn_server.send(create.clone()).await.unwrap());
    let saved = conn_server.thread("family").await.unwrap()["modelSelection"].clone();
    assert_eq!(saved["model"], "gpt-6.3-astra");
    assert_eq!(saved["options"], effort("high").unwrap());

    let mut newer = listing("gpt-6.10-astra");
    newer[0]["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"slug": "gpt-6.3-astra", "name": "Astra 6.3", "isLegacy": true}));
    conn_server.set_listing(newer);
    conn_server
        .send(message("family", "first", "first"))
        .await
        .unwrap();
    let first = run_to_end(&conn_server.engine, "family", "run:family:1").await;
    assert_eq!(first["runs"][0]["modelSelection"], saved);
    conn_server
        .send(with_selection(
            message("family", "next", "second"),
            family.clone(),
        ))
        .await
        .unwrap();
    let next = run_to_end(&conn_server.engine, "family", "run:family:2").await;
    assert_eq!(next["runs"][1]["modelSelection"]["model"], "gpt-6.10-astra");
    assert_eq!(next["runs"][0]["modelSelection"], saved);
    let mut invalid = family.clone();
    invalid["options"]["reasoningEffort"] = json!("low");
    assert!(
        conn_server
            .refused(model_set("family", "bad", invalid))
            .await
            .contains("gpt-6.10-astra")
    );
    // The instance is gone; another one still names the catalog's families.
    let mut other = codex_entry(CODEX, &["high"]);
    other["modelFamilies"] = json!(["astra"]);
    conn_server.set_listing(vec![other]);
    assert!(conn_server.send(create).await.unwrap());
    assert!(
        conn_server
            .refused(model_set("family", "missing", family))
            .await
            .contains("unavailable")
    );
    assert_eq!(conn_server.provider_work().0, 2);
}

#[tokio::test]
async fn model_family_restart_continuation_keeps_original_provider_thread_and_model() {
    let db = TempDb::new("family-restart");
    let start = |id: &str| {
        let host = Arc::new(SelectionHost::default());
        let mut entry = codex_entry(CODEX, &["high"]);
        entry["models"][0]["slug"] = json!(id);
        entry["models"][0]["capabilities"]["family"] = json!({"key":"astra","label":"Astra"});
        entry["modelFamilies"] = json!(["astra"]);
        *host.listing.lock().unwrap() = vec![entry];
        let mut config = EngineConfig::new(db.path());
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.providers = vec![Arc::new(FakeProvider::new(CODEX).with_driver("codex"))];
        config.host = Some(host);
        SqliteEngine::open(config).unwrap()
    };
    {
        let engine = start("gpt-6.3-astra");
        dispatch(
            &engine,
            with_selection(
                create("t1", "create"),
                json!({"instanceId":CODEX,"model":"astra"}),
            ),
        )
        .await;
        let mut thread = engine
            .subscribe_thread(from_json(json!({"threadId":"t1"})).unwrap())
            .await
            .unwrap();
        next(&mut thread).await;
        dispatch(&engine, message("t1", "first", "hang")).await;
        until_provider_turn(&mut thread).await;
        settled_statuses(&db, "provider-turn.start").await;
    }
    let engine = start("gpt-6.10-astra");
    let resumed = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(resumed["runs"][1]["restartContinuationOfRunId"], "run:t1:1");
    assert_eq!(
        resumed["runs"][1]["providerThreadId"],
        resumed["runs"][0]["providerThreadId"]
    );
    assert_eq!(
        resumed["runs"][1]["modelSelection"]["model"],
        "gpt-6.3-astra"
    );
    assert_eq!(
        resumed["thread"]["modelSelection"]["model"],
        "gpt-6.3-astra"
    );
}
