//! The provider admission hook for the ACP providers (Phase 2E-22): Grok CLI (`grok agent
//! stdio`) and Antigravity. One check in the engine's dispatch refuses an explicit model that
//! the selected instance does not list, and an explicit option the model does not advertise,
//! on every command path that starts work with a selection or saves one. The instance's
//! listing entry is found by its `instanceId` and its rule by the entry's `driver`, never by
//! the model name. A refusal names the model, the refused value and the allowed choices, never
//! the prompt. It leaves no thread row, worktree, session, message or run. An accepted
//! command's receipt still replays after the listing changes.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use conn_provider::Provider;

use crate::engine::DispatchError;

/// Grok CLI's default instance, an older CLI version.
const GROK: &str = "grok";
/// A custom Grok instance on a newer CLI version, which no longer lists [`GROK_OLD`].
const GROK_NEXT: &str = "grok-next";
/// Antigravity's default instance.
const AGY: &str = "antigravity";
/// A custom Antigravity instance.
const AGY_WEST: &str = "agy-west";

/// Listed by the old Grok CLI only.
const GROK_OLD: &str = "grok-4.7";
/// Listed by both Grok CLI versions.
const GROK_BUILD: &str = "grok-build";
/// Listed by the new Grok CLI only.
const GROK_NEW: &str = "grok-5";
/// A tiered Antigravity ID: the tier is part of the slug.
const TIERED: &str = "gemini-3-pro-high";
/// Another tier of the same family, listed on `agy-west` only.
const TIERED_LOW: &str = "gemini-3-pro-low";
/// An Antigravity model with no option descriptors.
const PLAIN: &str = "gemini-plain";
/// Text that a refusal must never repeat.
const PROMPT: &str = "private prompt text 9c21";

const EFFORT: &str = "reasoningEffort";
const THOUGHT: &str = "thought_level";

fn select(id: &str, ids: &[&str]) -> Value {
    let options: Vec<Value> = ids.iter().map(|c| json!({"id": c, "label": c})).collect();
    json!({"id": id, "label": id, "type": "select", "options": options})
}

fn model(slug: &str, descriptors: Vec<Value>) -> Value {
    json!({"slug": slug, "name": slug, "capabilities": {"optionDescriptors": descriptors}})
}

fn grok_model(slug: &str, efforts: &[&str]) -> Value {
    model(slug, vec![select(EFFORT, efforts)])
}

/// Antigravity's thinking option, as its listing writes it: a reasoning-role select.
fn agy_model(slug: &str, levels: &[&str]) -> Value {
    let mut descriptor = select(THOUGHT, levels);
    descriptor["role"] = json!("reasoning");
    model(slug, vec![descriptor])
}

fn entry(instance: &str, driver: &str, version: &str, models: Vec<Value>) -> Value {
    json!({"instanceId": instance, "driver": driver, "enabled": true, "status": "ready",
        "version": version, "models": models})
}

/// The default listing: two Grok CLI versions and two Antigravity instances.
fn listing() -> Vec<Value> {
    vec![
        entry(
            GROK,
            "grok",
            "0.9.0",
            vec![
                grok_model(GROK_BUILD, &["low", "high"]),
                grok_model(GROK_OLD, &["low", "medium", "high"]),
            ],
        ),
        entry(
            GROK_NEXT,
            "grok",
            "1.0.0",
            vec![
                grok_model(GROK_BUILD, &["low", "high"]),
                grok_model(GROK_NEW, &["low", "high", "xhigh"]),
            ],
        ),
        entry(
            AGY,
            "antigravity",
            "1.4.0",
            vec![agy_model(TIERED, &["low", "high"]), model(PLAIN, vec![])],
        ),
        entry(
            AGY_WEST,
            "antigravity",
            "1.4.0",
            vec![agy_model(TIERED, &["low"]), agy_model(TIERED_LOW, &["low"])],
        ),
    ]
}

fn selection(instance: &str, model: &str, options: Option<Value>) -> Value {
    let mut s = json!({"instanceId": instance, "model": model});
    if let Some(options) = options {
        s["options"] = options;
    }
    s
}

fn opt(id: &str, value: &str) -> Option<Value> {
    Some(json!([{"id": id, "value": value}]))
}

/// MCP's object form, which the engine normalizes to the array.
fn object_opt(id: &str, value: &str) -> Option<Value> {
    Some(json!({ id: value }))
}

#[derive(Default)]
struct SelectionHost {
    listing: Mutex<Vec<Value>>,
    disabled: Mutex<HashSet<String>>,
    provisioned: AtomicUsize,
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
        Box::pin(std::future::ready(Ok(())))
    }
}

struct ConnServer {
    _db: TempDb,
    engine: SqliteEngine,
    host: Arc<SelectionHost>,
    providers: Vec<Arc<FakeProvider>>,
}

impl ConnServer {
    fn new(name: &str) -> Self {
        Self::with(name, |_| {})
    }

    fn with(name: &str, configure: impl FnOnce(&mut EngineConfig)) -> Self {
        let db = TempDb::new(&format!("acp-selection-{name}"));
        let host = Arc::new(SelectionHost::default());
        *host.listing.lock().unwrap() = listing();
        let providers: Vec<Arc<FakeProvider>> = [
            (GROK, "grok"),
            (GROK_NEXT, "grok"),
            (AGY, "antigravity"),
            (AGY_WEST, "antigravity"),
            ("codex", "codex"),
        ]
        .into_iter()
        .map(|(id, driver)| Arc::new(FakeProvider::new(id).with_driver(driver)))
        .collect();
        let mut config = EngineConfig::new(db.path());
        config.home = Some(db.0.join("home"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.providers = providers
            .iter()
            .map(|p| p.clone() as Arc<dyn conn_provider::Provider>)
            .collect();
        config.host = Some(host.clone());
        configure(&mut config);
        Self {
            engine: SqliteEngine::open(config).unwrap(),
            _db: db,
            host,
            providers,
        }
    }

    fn provider(&self, instance: &str) -> &FakeProvider {
        self.providers
            .iter()
            .find(|p| p.instance_id().as_str() == instance)
            .unwrap()
    }

    fn set_listing(&self, listing: Vec<Value>) {
        *self.host.listing.lock().unwrap() = listing;
    }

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
        self.providers.iter().fold((0, 0), |(starts, sessions), p| {
            let started = p
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.starts_with("start"))
                .count();
            (
                starts + started,
                sessions + p.sessions.load(Ordering::SeqCst),
            )
        })
    }

    async fn thread(&self, thread: &str) -> Option<Value> {
        self.engine.thread_record(thread.to_owned()).await.unwrap()
    }

    async fn records(&self, thread: &str) -> (usize, usize) {
        let p = projection(&self.engine, thread).await;
        (user_messages(&p), record_count(&p, "runs"))
    }

    async fn create_idle(&self, thread: &str, selection: Value) {
        let mut c = create(thread, &format!("create-{thread}"));
        c["modelSelection"] = selection;
        self.send(c).await.unwrap();
    }

    /// Creates `thread` on `selection` and runs one turn, so it holds a provider session.
    async fn with_session(&self, thread: &str, selection: Value) {
        self.create_idle(thread, selection).await;
        self.send(message(thread, &format!("first-{thread}"), "first"))
            .await
            .unwrap();
        let run = first_run(&self.engine, thread).await;
        run_to_end(&self.engine, thread, &run).await;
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

/// The refusal's shape: one line within the public 512-byte bound, naming each part, never
/// the prompt.
fn assert_names(refusal: &str, parts: &[&str]) {
    for part in parts {
        assert!(refusal.contains(part), "{part} missing: {refusal}");
    }
    assert!(!refusal.contains(PROMPT), "{refusal}");
    assert!(refusal.len() <= 512, "{refusal}");
    assert!(!refusal.chars().any(char::is_control), "{refusal}");
}

/// An unlisted model's refusal: the instance, the model and the models it lists.
fn assert_model_refused(refusal: &str, instance: &str, model: &str, allowed: &str) {
    assert_names(refusal, &[instance, &format!("Model {model} "), allowed]);
    assert!(refusal.contains("is not listed"), "{refusal}");
}

/// An unadvertised option value's refusal: the model, the option, the value and its choices.
fn assert_option_refused(
    refusal: &str,
    instance: &str,
    model: &str,
    option: &str,
    value: &str,
    allowed: &str,
) {
    assert_names(
        refusal,
        &[instance, model, option, &format!("\"{value}\""), allowed],
    );
}

/// Thread create, directly with a first message and as a worktree launch, for both drivers:
/// an unlisted model (one CLI version lists it, the other does not), an unlisted tier and an
/// unadvertised option are refused with no thread, worktree, session or turn.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_thread_create() {
    let s = ConnServer::new("create");
    let mut c = create("t-create", "create-1");
    c["initialMessage"] = json!({"messageId": "m-1", "text": PROMPT, "attachments": []});
    let cases = [
        // The old CLI's model on the new CLI's instance.
        (
            selection(GROK_NEXT, GROK_OLD, None),
            GROK_NEXT,
            "grok-build, grok-5",
        ),
        // A tier the default Antigravity instance does not list: not mapped to another tier.
        (
            selection(AGY, TIERED_LOW, None),
            AGY,
            "gemini-3-pro-high, gemini-plain",
        ),
        (
            selection(AGY, "gemini-3-pro", None),
            AGY,
            "gemini-3-pro-high, gemini-plain",
        ),
    ];
    for (target, instance, allowed) in cases {
        let model = target["model"].as_str().unwrap().to_owned();
        let refusal = s.refused(with_selection(c.clone(), target)).await;
        assert_model_refused(&refusal, instance, &model, allowed);
        assert!(s.thread("t-create").await.is_none());
    }
    // Unadvertised option values, array and object form.
    let refusal = s
        .refused(with_selection(
            c.clone(),
            selection(GROK, GROK_OLD, opt(EFFORT, "xhigh")),
        ))
        .await;
    assert_option_refused(
        &refusal,
        GROK,
        GROK_OLD,
        EFFORT,
        "xhigh",
        "low, medium, high",
    );
    let refusal = s
        .refused(with_selection(
            c.clone(),
            selection(AGY_WEST, TIERED, object_opt(THOUGHT, "high")),
        ))
        .await;
    assert_option_refused(&refusal, AGY_WEST, TIERED, THOUGHT, "high", "low");
    // An option the model does not advertise at all.
    let refusal = s
        .refused(with_selection(
            c.clone(),
            selection(AGY, TIERED, opt(EFFORT, "low")),
        ))
        .await;
    assert_names(&refusal, &[AGY, TIERED, EFFORT, THOUGHT]);
    // The first message's own selection is checked too.
    let mut inner = with_selection(c.clone(), selection(GROK, GROK_BUILD, None));
    inner["initialMessage"]["modelSelection"] = selection(GROK, GROK_NEW, None);
    assert_model_refused(
        &s.refused(inner).await,
        GROK,
        GROK_NEW,
        "grok-build, grok-4.7",
    );
    assert!(s.thread("t-create").await.is_none());

    // A worktree launch is refused before its worktree is made.
    let mut launch = launch_input("launch-1", "t-launch", PROMPT);
    launch["modelSelection"] = selection(AGY_WEST, PLAIN, None);
    launch["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    let refusal = launch_refusal(s.engine.launch_thread(launch.clone()).await);
    assert_model_refused(
        &refusal,
        AGY_WEST,
        PLAIN,
        "gemini-3-pro-high, gemini-3-pro-low",
    );
    let mut grok_launch = launch.clone();
    grok_launch["modelSelection"] = selection(GROK, GROK_BUILD, opt(EFFORT, "medium"));
    let refusal = launch_refusal(s.engine.launch_thread(grok_launch).await);
    assert_option_refused(&refusal, GROK, GROK_BUILD, EFFORT, "medium", "low, high");
    assert!(s.thread("t-launch").await.is_none());
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 0);
    assert_eq!(s.provider_work(), (0, 0));

    // Accepted: the same model on the CLI that lists it, the tiered ID as given with its
    // option, omitted options, and the corrected launch under the same request ID.
    s.send(with_selection(
        c,
        selection(GROK, GROK_OLD, opt(EFFORT, "medium")),
    ))
    .await
    .unwrap();
    let run = first_run(&s.engine, "t-create").await;
    run_to_end(&s.engine, "t-create", &run).await;
    s.create_idle("t-tier", selection(AGY, TIERED, opt(THOUGHT, "high")))
        .await;
    assert_eq!(
        s.thread("t-tier").await.unwrap()["modelSelection"],
        selection(AGY, TIERED, opt(THOUGHT, "high"))
    );
    s.create_idle("t-west", selection(AGY_WEST, TIERED_LOW, None))
        .await;
    s.create_idle(
        "t-next",
        selection(GROK_NEXT, GROK_NEW, object_opt(EFFORT, "xhigh")),
    )
    .await;
    launch["modelSelection"] = selection(AGY_WEST, TIERED_LOW, opt(THOUGHT, "low"));
    s.engine.launch_thread(launch).await.unwrap();
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 1);
}

/// `provider.switch` between the ACP providers: a target the listing does not allow is
/// refused, and the thread keeps its instance, selection and session.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_provider_switch() {
    let s = ConnServer::new("switch");
    s.with_session("t1", selection(GROK, GROK_OLD, None)).await;
    let before = s.thread("t1").await.unwrap();
    let closed = s.provider(GROK).closed.load(Ordering::SeqCst);
    let refusal = s
        .refused(switch("t1", "switch-1", selection(AGY, TIERED_LOW, None)))
        .await;
    assert_model_refused(&refusal, AGY, TIERED_LOW, "gemini-3-pro-high");
    let refusal = s
        .refused(switch(
            "t1",
            "switch-1",
            selection(AGY, TIERED, opt(THOUGHT, "max")),
        ))
        .await;
    assert_option_refused(&refusal, AGY, TIERED, THOUGHT, "max", "low, high");
    // Grok to Grok: the old CLI's model is not on the new CLI.
    let refusal = s
        .refused(switch(
            "t1",
            "switch-1",
            selection(GROK_NEXT, GROK_OLD, None),
        ))
        .await;
    assert_model_refused(&refusal, GROK_NEXT, GROK_OLD, "grok-build, grok-5");
    let after = s.thread("t1").await.unwrap();
    assert_eq!(after["providerInstanceId"], GROK);
    assert_eq!(after["modelSelection"], before["modelSelection"]);
    assert_eq!(s.provider(GROK).closed.load(Ordering::SeqCst), closed);
    assert_eq!(s.provider(AGY).sessions.load(Ordering::SeqCst), 0);
    // The same command ID goes through once corrected: a refusal is not recorded.
    s.send(switch(
        "t1",
        "switch-1",
        selection(AGY, TIERED, opt(THOUGHT, "high")),
    ))
    .await
    .unwrap();
    assert_eq!(s.thread("t1").await.unwrap()["providerInstanceId"], AGY);
}

/// `thread.model-selection.set` on a thread with a live session, for both drivers.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_set_with_session() {
    let s = ConnServer::new("set-session");
    s.with_session("g", selection(GROK, GROK_BUILD, None)).await;
    s.with_session("a", selection(AGY, TIERED, None)).await;
    let saved_g = s.thread("g").await.unwrap()["modelSelection"].clone();
    let saved_a = s.thread("a").await.unwrap()["modelSelection"].clone();
    let refusal = s
        .refused(model_set("g", "set-g", selection(GROK, GROK_NEW, None)))
        .await;
    assert_model_refused(&refusal, GROK, GROK_NEW, "grok-build, grok-4.7");
    let refusal = s
        .refused(model_set(
            "g",
            "set-g",
            selection(GROK, GROK_BUILD, object_opt(EFFORT, "medium")),
        ))
        .await;
    assert_option_refused(&refusal, GROK, GROK_BUILD, EFFORT, "medium", "low, high");
    let refusal = s
        .refused(model_set(
            "a",
            "set-a",
            selection(AGY, TIERED, opt(THOUGHT, "medium")),
        ))
        .await;
    assert_option_refused(&refusal, AGY, TIERED, THOUGHT, "medium", "low, high");
    let refusal = s
        .refused(model_set("a", "set-a", selection(AGY, TIERED_LOW, None)))
        .await;
    assert_model_refused(&refusal, AGY, TIERED_LOW, "gemini-3-pro-high");
    assert_eq!(s.thread("g").await.unwrap()["modelSelection"], saved_g);
    assert_eq!(s.thread("a").await.unwrap()["modelSelection"], saved_a);
    assert!(
        s.provider(GROK)
            .applied_selections
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        s.provider(AGY)
            .applied_selections
            .lock()
            .unwrap()
            .is_empty()
    );
    // Corrected, the same command IDs apply.
    s.send(model_set(
        "g",
        "set-g",
        selection(GROK, GROK_OLD, opt(EFFORT, "medium")),
    ))
    .await
    .unwrap();
    s.send(model_set("a", "set-a", selection(AGY, PLAIN, None)))
        .await
        .unwrap();
    assert_eq!(
        s.thread("g").await.unwrap()["modelSelection"],
        selection(GROK, GROK_OLD, opt(EFFORT, "medium"))
    );
}

/// `thread.model-selection.set` on an idle thread with no session, also through the engine's
/// public dispatch: the refusal is the bounded `Rejected` detail.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_set_without_session() {
    let s = ConnServer::new("set-idle");
    s.create_idle("g", selection(GROK_NEXT, GROK_NEW, None))
        .await;
    s.create_idle("a", selection(AGY_WEST, TIERED, None)).await;
    let refusal = s
        .refused(model_set(
            "g",
            "set-1",
            selection(GROK_NEXT, GROK_NEW, opt(EFFORT, "medium")),
        ))
        .await;
    assert_option_refused(
        &refusal,
        GROK_NEXT,
        GROK_NEW,
        EFFORT,
        "medium",
        "low, high, xhigh",
    );
    for (thread, target, instance, model, allowed) in [
        (
            "g",
            selection(GROK_NEXT, GROK_OLD, None),
            GROK_NEXT,
            GROK_OLD,
            "grok-build, grok-5",
        ),
        (
            "a",
            selection(AGY_WEST, PLAIN, None),
            AGY_WEST,
            PLAIN,
            "gemini-3-pro-high, gemini-3-pro-low",
        ),
    ] {
        let public = s
            .engine
            .dispatch(from_json(model_set(thread, "set-2", target)).unwrap())
            .await;
        let Err(EngineError::Rejected(error)) = public else {
            panic!("expected a refusal");
        };
        let detail = to_json(&error)["detail"].as_str().unwrap().to_owned();
        assert_model_refused(&detail, instance, model, allowed);
    }
    assert_eq!(
        s.thread("g").await.unwrap()["modelSelection"],
        selection(GROK_NEXT, GROK_NEW, None)
    );
    assert_eq!(s.provider_work(), (0, 0));
    // Omitted choices stay omitted and are accepted.
    s.send(model_set(
        "a",
        "set-3",
        selection(AGY_WEST, TIERED_LOW, None),
    ))
    .await
    .unwrap();
    assert_eq!(
        s.thread("a").await.unwrap()["modelSelection"],
        selection(AGY_WEST, TIERED_LOW, None)
    );
}

/// An idle thread's first run checks its saved selection against the listing now: a model
/// accepted earlier and withdrawn by a CLI update since refuses the first send with no
/// message, run or session. A thread that already ran is not checked again.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_first_idle_run() {
    let s = ConnServer::new("first-run");
    s.create_idle("g", selection(GROK, GROK_OLD, opt(EFFORT, "high")))
        .await;
    s.create_idle("a", selection(AGY, TIERED, opt(THOUGHT, "high")))
        .await;
    // The Grok CLI updates and drops its old model; Antigravity drops its high level.
    let mut changed = listing();
    changed[0]["models"] = json!([
        grok_model(GROK_BUILD, &["low", "high"]),
        grok_model(GROK_NEW, &["low"])
    ]);
    changed[2]["models"] = json!([agy_model(TIERED, &["low"])]);
    s.set_listing(changed.clone());
    let send_g = queued(message("g", "send-g", PROMPT));
    let send_a = message("a", "send-a", PROMPT);
    for _ in 0..2 {
        assert_model_refused(
            &s.refused(send_g.clone()).await,
            GROK,
            GROK_OLD,
            "grok-build, grok-5",
        );
        assert_option_refused(
            &s.refused(send_a.clone()).await,
            AGY,
            TIERED,
            THOUGHT,
            "high",
            "low",
        );
    }
    assert_eq!(s.records("g").await, (0, 0));
    assert_eq!(s.records("a").await, (0, 0));
    assert_eq!(s.provider_work(), (0, 0));
    // The same sends go through once each thread's selection is corrected.
    s.send(model_set("g", "fix-g", selection(GROK, GROK_NEW, None)))
        .await
        .unwrap();
    s.send(model_set("a", "fix-a", selection(AGY, TIERED, None)))
        .await
        .unwrap();
    s.send(send_g).await.unwrap();
    s.send(send_a).await.unwrap();
    for thread in ["g", "a"] {
        let run = first_run(&s.engine, thread).await;
        assert_eq!(
            run_to_end(&s.engine, thread, &run).await["runs"][0]["status"],
            "completed"
        );
    }
    // A later message without a selection on a thread that ran is not checked again.
    changed[0]["models"] = json!([grok_model(GROK_BUILD, &["low"])]);
    s.set_listing(changed);
    s.send(message("g", "send-g-2", "again")).await.unwrap();
    assert_eq!(s.records("g").await.1, 2);
}

/// A message's own selection is checked, queued and immediate, with or without an instance.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_message_with_selection() {
    let s = ConnServer::new("message");
    s.with_session("a", selection(AGY, TIERED, None)).await;
    let work = s.provider_work();
    let cases = [
        (selection(AGY, TIERED, opt(THOUGHT, "max")), true),
        (selection(AGY, TIERED, object_opt(THOUGHT, "max")), true),
        // Without an instance the message runs on the thread's: Antigravity's list applies,
        // even though the model name looks like Grok's.
        (json!({"model": GROK_BUILD}), false),
        (
            json!({"model": TIERED, "options": [{"id": THOUGHT, "value": "max"}]}),
            true,
        ),
    ];
    for (n, (target, option)) in cases.into_iter().enumerate() {
        let send = with_selection(message("a", &format!("m-{n}"), PROMPT), target);
        for command in [send.clone(), queued(send)] {
            let refusal = s.refused(command).await;
            if option {
                assert_option_refused(&refusal, AGY, TIERED, THOUGHT, "max", "low, high");
            } else {
                assert_model_refused(&refusal, AGY, GROK_BUILD, "gemini-3-pro-high, gemini-plain");
            }
        }
    }
    // To a Grok instance: that instance's list applies.
    let send = with_selection(
        message("a", "m-grok", PROMPT),
        selection(GROK_NEXT, GROK_OLD, None),
    );
    assert_model_refused(
        &s.refused(send).await,
        GROK_NEXT,
        GROK_OLD,
        "grok-build, grok-5",
    );
    assert_eq!(s.records("a").await, (1, 1));
    assert_eq!(s.provider_work(), work);
    // Accepted: a listed option, and an omitted one.
    s.send(with_selection(
        message("a", "m-ok", "ok"),
        selection(AGY, TIERED, opt(THOUGHT, "low")),
    ))
    .await
    .unwrap();
    assert_eq!(s.records("a").await.1, 2);
}

/// A thread that ran keeps a model that no list has any more, with its options: its own
/// selection on a message or an effort change is accepted. Another thread cannot pick it.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_open_thread_keeps_an_unlisted_model() {
    let s = ConnServer::new("open-thread");
    let own = |effort: &str| selection(GROK, GROK_OLD, opt(EFFORT, effort));
    s.with_session("ran", own("high")).await;
    s.create_idle("idle", own("high")).await;
    s.set_listing(vec![entry(
        GROK,
        "grok",
        "1.0.0",
        vec![grok_model(GROK_NEW, &["low"])],
    )]);
    let send =
        |thread: &str| with_selection(message(thread, &format!("m-{thread}"), "on"), own("high"));
    s.send(send("ran")).await.unwrap();
    assert_eq!(s.records("ran").await.1, 2);
    let second = projection(&s.engine, "ran").await["runs"][1]["id"].clone();
    run_to_end(&s.engine, "ran", second.as_str().unwrap()).await;
    s.send(model_set("ran", "set-ran", own("low")))
        .await
        .unwrap();
    assert_eq!(s.thread("ran").await.unwrap()["modelSelection"], own("low"));
    assert_model_refused(&s.refused(send("idle")).await, GROK, GROK_OLD, "grok-5");
    // While the model is listed, its efforts are checked as before.
    s.set_listing(listing());
    let refusal = s.refused(model_set("ran", "set-max", own("max"))).await;
    assert_option_refused(&refusal, GROK, GROK_OLD, EFFORT, "max", "low, medium, high");
}

/// A thread the store upgrade marked keeps the session's own model although no client sends the
/// mark, listed or not. Naming another model drops the mark: `grok-build` is exact after that.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_keeps_the_session_model_of_an_upgraded_thread() {
    let s = ConnServer::new("session-model");
    let mark = json!({"id": "sessionModel", "value": GROK_BUILD});
    let effort = json!({"id": EFFORT, "value": "low"});
    s.with_session("old", selection(GROK, GROK_BUILD, Some(json!([mark]))))
        .await;
    let sent = with_selection(
        message("old", "m-2", "again"),
        selection(GROK, GROK_BUILD, Some(json!([effort]))),
    );
    s.send(sent).await.unwrap();
    let run = projection(&s.engine, "old").await["runs"][1].clone();
    let options = json!([effort, mark]);
    assert_eq!(run["modelSelection"]["options"], options);
    run_to_end(&s.engine, "old", run["id"].as_str().unwrap()).await;
    let options_after = |command: &'static str, selection: Value| {
        let s = &s;
        async move {
            s.send(model_set("old", command, selection)).await.unwrap();
            s.thread("old").await.unwrap()["modelSelection"]["options"].clone()
        }
    };
    let build = || selection(GROK, GROK_BUILD, None);
    assert_eq!(options_after("set-1", build()).await, json!([mark]));
    let other = selection(GROK, GROK_OLD, None);
    assert_eq!(options_after("set-2", other).await, Value::Null);
    assert_eq!(options_after("set-3", build()).await, Value::Null);
}

/// The retention sweep deletes a quiet thread's runs. The thread still ran, so it keeps its
/// unlisted model when the user returns, with and without a selection on the message.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_swept_thread_keeps_an_unlisted_model() {
    let clock = Arc::new(crate::ManualClock::at(1_797_500_000_000));
    let s = ConnServer::with("swept-thread", |config| config.clock = clock.clone());
    let own = selection(GROK, GROK_OLD, opt(EFFORT, "high"));
    for thread in ["bare", "named"] {
        s.with_session(thread, own.clone()).await;
        super::retention::settle(&s.engine, thread, &format!("settle-{thread}")).await;
    }
    clock.advance(Duration::from_secs(20 * 24 * 3600));
    let report = s.engine.maintenance_sweep(14).await.unwrap();
    assert_eq!(report.threads_cleaned, 2);
    s.set_listing(vec![entry(
        GROK,
        "grok",
        "1.0.0",
        vec![grok_model(GROK_NEW, &["low"])],
    )]);
    for thread in ["bare", "named"] {
        assert_eq!(s.records(thread).await, (0, 0), "{thread} was swept");
        super::retention::unsettle(&s.engine, thread, &format!("back-{thread}")).await;
        let mut send = message(thread, &format!("m-{thread}"), "back");
        if thread == "named" {
            send = with_selection(send, own.clone());
        }
        s.send(send).await.unwrap();
        let run = run_to_end(&s.engine, thread, &format!("run:{thread}:2")).await;
        assert_eq!(run["runs"][0]["modelSelection"], own, "{thread}");
    }
}

/// Accepted commands replay their receipts after the listing withdraws their choices; a new
/// command is checked against the listing now.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_replay_after_capability_change() {
    let s = ConnServer::new("replay");
    let mut c = create("g", "create-g");
    c["modelSelection"] = selection(GROK, GROK_OLD, opt(EFFORT, "medium"));
    s.send(c.clone()).await.unwrap();
    let send = with_selection(
        message("g", "send-1", "first"),
        selection(GROK, GROK_OLD, opt(EFFORT, "medium")),
    );
    s.send(send.clone()).await.unwrap();
    let run = first_run(&s.engine, "g").await;
    run_to_end(&s.engine, "g", &run).await;
    let set = model_set("g", "set-1", selection(AGY, TIERED, opt(THOUGHT, "high")));
    s.send(set.clone()).await.unwrap();
    let mut launch = launch_input("launch-a", "a", PROMPT);
    launch["modelSelection"] = selection(AGY_WEST, TIERED_LOW, None);
    launch["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    let launched = s.engine.launch_thread(launch.clone()).await.unwrap();
    let work = s.provider_work();

    // Both CLIs change: the old Grok model and every Antigravity list are gone.
    s.set_listing(vec![
        entry(GROK, "grok", "1.0.0", vec![grok_model(GROK_NEW, &["low"])]),
        entry(AGY, "antigravity", "1.5.0", vec![model(PLAIN, vec![])]),
        entry(AGY_WEST, "antigravity", "1.5.0", vec![model(PLAIN, vec![])]),
    ]);
    for command in [c, send.clone(), set] {
        assert_eq!(s.send(command).await, Ok(true), "replayed");
    }
    let replayed = s.engine.launch_thread(launch).await.unwrap();
    assert_eq!(replayed["threadId"], launched["threadId"]);
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 1);
    assert_eq!(s.records("g").await, (1, 1));
    assert_eq!(first_run(&s.engine, "g").await, run);
    assert_eq!(s.provider_work(), work);
    // A new request validates against the current list.
    let mut fresh = send;
    fresh["commandId"] = json!("send-2");
    fresh["messageId"] = json!("message:send-2");
    assert_model_refused(&s.refused(fresh).await, GROK, GROK_OLD, "grok-5");
}

/// Before the CLI has reported (no `models`, an empty list, or a status other than `ready`) the
/// entry has what the Hub and the settings name. A model on it runs, at an effort it lists, and
/// an option it does not describe is the CLI's to judge. Any other model is refused, and the
/// refusal says the list is not complete.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_is_checked_before_the_cli_reports() {
    let s = ConnServer::new("absent");
    let mut pending = entry(
        GROK_NEXT,
        "grok",
        "1.0.0",
        vec![grok_model(GROK_BUILD, &["low"])],
    );
    pending["status"] = json!("warning");
    let mut no_models = entry(AGY, "antigravity", "1.4.0", vec![]);
    no_models.as_object_mut().unwrap().remove("models");
    s.set_listing(vec![
        entry(GROK, "grok", "0.9.0", vec![]),
        pending,
        no_models,
    ]);
    for (n, (instance, model)) in [(GROK, GROK_OLD), (GROK_NEXT, GROK_NEW), (AGY, TIERED)]
        .into_iter()
        .enumerate()
    {
        let refusal = s
            .refused(with_selection(
                create(&format!("t{n}"), &format!("c-{n}")),
                selection(instance, model, None),
            ))
            .await;
        assert_names(&refusal, &[instance, model, "once the provider is ready"]);
        assert!(s.thread(&format!("t{n}")).await.is_none());
    }
    let refusal = s
        .refused(with_selection(
            create("t-effort", "c-effort"),
            selection(GROK_NEXT, GROK_BUILD, opt(EFFORT, "turbo")),
        ))
        .await;
    assert_option_refused(&refusal, GROK_NEXT, GROK_BUILD, EFFORT, "turbo", "low");
    s.create_idle(
        "t-listed",
        selection(GROK_NEXT, GROK_BUILD, opt(EFFORT, "low")),
    )
    .await;
    s.create_idle(
        "t-option",
        selection(GROK_NEXT, GROK_BUILD, opt("speed", "x")),
    )
    .await;
    // Antigravity's own default needs no list.
    s.create_idle("t-default", selection(AGY, "antigravity-default", None))
        .await;
    assert_eq!(s.provider_work(), (0, 0));
}

/// What a reported entry leaves to the provider: the options of a model with no descriptors, a
/// select with no choices, an omitted model and blank option values.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_leaves_what_the_listing_does_not_describe() {
    let s = ConnServer::new("undescribed");
    let mut listing = listing();
    listing[3]["models"] = json!([
        model(PLAIN, vec![]),
        model(TIERED, vec![select(THOUGHT, &[])])
    ]);
    s.set_listing(listing);
    s.create_idle("t4", selection(AGY_WEST, PLAIN, opt("anything", "x")))
        .await;
    s.create_idle("t5", selection(AGY_WEST, TIERED, opt(THOUGHT, "x")))
        .await;
    s.create_idle("t6", json!({"instanceId": AGY_WEST})).await;
    s.create_idle("t7", selection(GROK, GROK_OLD, opt(EFFORT, " ")))
        .await;
    s.create_idle(
        "t8",
        selection(AGY, TIERED, Some(json!([{"id": THOUGHT, "value": null}]))),
    )
    .await;
    // The first run of a thread with a blank choice starts on the model's default.
    s.send(message("t7", "send-t7", "go")).await.unwrap();
    assert_eq!(s.records("t7").await, (1, 1));
}

/// The rule follows the listing entry's driver for the selection's `instanceId`, never the
/// model name: a Grok-looking model on a Codex instance, an instance ID that names another
/// driver, and an instance the listing does not name.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_looks_up_by_instance_and_driver() {
    let s = ConnServer::new("driver");
    let mut listing = listing();
    // An instance whose ID reads "antigravity" but whose driver is Grok's.
    listing[2] = entry(AGY, "grok", "1.0.0", vec![grok_model(GROK_BUILD, &["low"])]);
    listing.push(json!({"instanceId": "codex", "driver": "codex", "enabled": true,
        "status": "ready", "models": [{"slug": GROK_OLD, "capabilities": {"optionDescriptors": []}}]}));
    s.set_listing(listing);
    // Grok's rule on the instance named "antigravity".
    let refusal = s
        .refused(with_selection(
            create("t1", "c-1"),
            selection(AGY, TIERED, None),
        ))
        .await;
    assert_names(&refusal, &["Grok instance antigravity", TIERED, GROK_BUILD]);
    let refusal = s
        .refused(with_selection(
            create("t1", "c-1"),
            selection(AGY, GROK_BUILD, opt(EFFORT, "high")),
        ))
        .await;
    assert_option_refused(&refusal, AGY, GROK_BUILD, EFFORT, "high", "low");
    // A Grok model name on a Codex instance is Codex's business, not the ACP rule's.
    s.create_idle("t2", selection("codex", GROK_OLD, opt(THOUGHT, "high")))
        .await;
    // An instance the listing does not name is left to the dispatch admission.
    s.create_idle(
        "third",
        selection("grok-unlisted", GROK_OLD, opt(EFFORT, "xhigh")),
    )
    .await;
    // No substitution: an accepted selection is stored exactly as sent.
    s.create_idle("t4", selection(AGY, GROK_BUILD, opt(EFFORT, "low")))
        .await;
    assert_eq!(
        s.thread("t4").await.unwrap()["modelSelection"],
        selection(AGY, GROK_BUILD, opt(EFFORT, "low"))
    );
}

/// The refusal stays within the public bound when names are long or multiline, and an
/// unlisted-model refusal lists the allowed models.
/// Antigravity's `antigravity-default` keeps the session's own model. The ready listing names
/// it only in the default model's `aliases`, so it is admitted on every path, and its options
/// are judged against that model. With no model carrying the alias it still passes. Any other
/// advertised alias resolves to its model too.
#[tokio::test(flavor = "current_thread")]
async fn acp_selection_default_placeholder_and_aliases() {
    const DEFAULT: &str = "antigravity-default";
    let s = ConnServer::new("alias");
    let mut listing = listing();
    let mut flash = agy_model("gemini-3.8-flash", &["low", "high"]);
    flash["isDefault"] = json!(true);
    flash["aliases"] = json!([DEFAULT, "flash-latest"]);
    listing[2]["models"] = json!([flash, model(PLAIN, vec![])]);
    // `agy-west` lists models but none carries the alias.
    s.set_listing(listing);

    // Create, with a first message carrying the placeholder too.
    let mut c = create("t1", "create-1");
    c["modelSelection"] = selection(AGY, DEFAULT, None);
    c["initialMessage"] = json!({"messageId": "m-1", "text": "go", "attachments": [],
        "modelSelection": selection(AGY, DEFAULT, opt(THOUGHT, "high"))});
    s.send(c).await.unwrap();
    let run = first_run(&s.engine, "t1").await;
    run_to_end(&s.engine, "t1", &run).await;
    // Stored as sent: no substitution of the resolved slug.
    assert_eq!(
        s.thread("t1").await.unwrap()["modelSelection"],
        selection(AGY, DEFAULT, None)
    );
    // A worktree launch, and the instance without the alias.
    let mut launch = launch_input("launch-1", "t-launch", "go");
    launch["modelSelection"] = selection(AGY, DEFAULT, None);
    launch["workspaceStrategy"] = json!({"type": "worktree", "baseRef": "main"});
    s.engine.launch_thread(launch).await.unwrap();
    assert_eq!(s.host.provisioned.load(Ordering::SeqCst), 1);
    s.create_idle("t-west", selection(AGY_WEST, DEFAULT, None))
        .await;
    // Set with a session, a message with the selection, and an alias in any case.
    s.send(model_set(
        "t1",
        "set-1",
        selection(AGY, "Flash-Latest", opt(THOUGHT, "low")),
    ))
    .await
    .unwrap();
    s.send(with_selection(
        message("t1", "m-2", "again"),
        selection(AGY, DEFAULT, opt(THOUGHT, "low")),
    ))
    .await
    .unwrap();
    // Switch to the placeholder, set it without a session, and its first idle run.
    s.with_session("g", selection(GROK, GROK_BUILD, None)).await;
    s.send(switch("g", "switch-1", selection(AGY, DEFAULT, None)))
        .await
        .unwrap();
    assert_eq!(s.thread("g").await.unwrap()["providerInstanceId"], AGY);
    s.create_idle("t2", selection(AGY, PLAIN, None)).await;
    s.send(model_set("t2", "set-2", selection(AGY, DEFAULT, None)))
        .await
        .unwrap();
    s.send(message("t2", "first-t2", "go")).await.unwrap();
    assert_eq!(s.records("t2").await, (1, 1));

    // The alias's model decides the options: a level it does not offer is refused, naming the
    // placeholder as sent.
    let refusal = s
        .refused(with_selection(
            create("third", "create-3"),
            selection(AGY, DEFAULT, opt(THOUGHT, "max")),
        ))
        .await;
    assert_option_refused(&refusal, AGY, DEFAULT, THOUGHT, "max", "low, high");
    assert!(s.thread("third").await.is_none());
    // The placeholder is Antigravity's only: on Grok it is an unlisted model.
    let refusal = s
        .refused(with_selection(
            create("t4", "create-4"),
            selection(GROK, DEFAULT, None),
        ))
        .await;
    assert_model_refused(&refusal, GROK, DEFAULT, "grok-build, grok-4.7");
}

#[test]
fn acp_selection_refusal_is_bounded() {
    let mut models: Vec<Value> = (0..80)
        .map(|n| grok_model(&format!("grok-model-{n:03}-{}", "x".repeat(20)), &["low"]))
        .collect();
    models.push(grok_model(GROK_BUILD, &["low"]));
    let listing = vec![entry(GROK, "grok", "1.0.0", models)];
    let long = selection(GROK, &format!("m\n{}", "€".repeat(400)), None);
    let refusal = crate::commands::check_selection(&listing, &long)
        .unwrap_err()
        .message;
    assert!(refusal.len() <= 512, "{}", refusal.len());
    assert!(!refusal.chars().any(char::is_control), "{refusal}");
    assert!(refusal.contains("Grok instance grok"), "{refusal}");
    let value = selection(
        GROK,
        GROK_BUILD,
        opt(EFFORT, &format!("v\n{}", "€".repeat(400))),
    );
    let refusal = crate::commands::check_selection(&listing, &value)
        .unwrap_err()
        .message;
    assert!(refusal.len() <= 512, "{}", refusal.len());
    assert!(!refusal.chars().any(char::is_control), "{refusal}");
    assert!(
        refusal.contains(GROK_BUILD) && refusal.contains("low"),
        "{refusal}"
    );
}

/// Each refusal names the refused part: a model the instance does not list, the model's
/// reasoning option (Antigravity's reasoning-role select, Grok's `reasoningEffort`), or any
/// other option.
#[test]
fn acp_selection_refusal_kinds() {
    use crate::SelectionRefusalKind::{Effort, Model, Option as Other};
    let mut listing = listing();
    listing[0]["models"][0]["capabilities"]["optionDescriptors"]
        .as_array_mut()
        .unwrap()
        .push(select("mode", &["fast"]));
    for (target, kind) in [
        (selection(GROK, "grok-unlisted", None), Model),
        (selection(GROK, GROK_BUILD, opt(EFFORT, "xhigh")), Effort),
        (selection(GROK, GROK_BUILD, opt("mode", "slow")), Other),
        (selection(GROK, GROK_BUILD, opt("unknown", "x")), Other),
        (selection(AGY, TIERED, opt(THOUGHT, "medium")), Effort),
    ] {
        let refusal = crate::commands::check_selection(&listing, &target).unwrap_err();
        assert_eq!(refusal.kind, kind, "{target}: {}", refusal.message);
    }
}
