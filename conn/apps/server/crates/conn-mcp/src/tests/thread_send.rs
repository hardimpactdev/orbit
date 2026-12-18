//! `conn_thread_send` against a run whose provider turn is not running yet, as T3's
//! `ThreadManagementService.sendToThread` resolves it: steer and restart need a running turn
//! (`latestSteerableRun`), and auto queues its own run behind a starting one.

use super::*;
use crate::view;

async fn projection(f: &Fixture, thread: &str) -> Value {
    f.service
        .config
        .engine
        .get_thread_projection(thread.into())
        .await
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn a_send_to_a_starting_run_queues_its_own_run() {
    let f = fixture("send-starting");
    let mut c = Client::open(&f.service, client(true)).await;
    // `slowstart`: the provider takes 300 ms to start the turn, so run 1 stays `starting`.
    let launched = c
        .ok(
            "conn_thread_launch",
            json!({
                "projectId": project_id(), "title": "Starting", "message": "slowstart",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let first = launched["runId"].as_str().unwrap().to_owned();
    // No provider turn runs yet: run 1 is still preparing or starting its turn.
    let p = projection(&f, &thread).await;
    assert!(
        view::steerable_run(&p).is_none(),
        "run 1 has a running turn: {}",
        p["runs"]
    );

    for mode in ["steer", "restart"] {
        let (code, message) = c
            .failure(
                "conn_thread_send",
                json!({"threadId": thread, "message": "nudge", "mode": mode}),
            )
            .await;
        assert_eq!(code, "thread_not_sendable", "{mode}: {message}");
    }

    let sent = c
        .ok(
            "conn_thread_send",
            json!({"threadId": thread, "message": "after", "mode": "auto"}),
        )
        .await;
    assert_eq!(sent["delivery"], "queued");
    assert_eq!(sent["status"], "queued");
    let second = sent["runId"].as_str().unwrap().to_owned();
    assert_ne!(second, first);
    let p = projection(&f, &thread).await;
    assert!(
        view::run_by_id(&p, &second).unwrap()["steerWhenReadyRunId"].is_null(),
        "an auto send never becomes a deferred steer"
    );

    // The caller waits on the run it was given, which runs its own turn after run 1.
    let waited = c
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "runId": second, "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(
        (waited["status"].as_str(), waited["timedOut"].as_bool()),
        (Some("completed"), Some(false)),
        "{waited}"
    );
    let p = projection(&f, &thread).await;
    assert_eq!(view::run_by_id(&p, &first).unwrap()["status"], "completed");
    let read = c
        .ok(
            "conn_thread_read",
            json!({"threadId": thread, "view": "activity", "afterPosition": -1, "limit": 100}),
        )
        .await;
    assert!(read.to_string().contains("echo: after"), "{read}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_send_steers_a_running_turn() {
    let f = fixture("send-running");
    let mut c = Client::open(&f.service, client(true)).await;
    // One thread each: the fake provider ends its turn once a steer reaches it.
    for mode in ["steer", "auto"] {
        let launched = c
            .ok(
                "conn_thread_launch",
                json!({
                    "projectId": project_id(), "title": mode, "message": "hang",
                    "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                }),
            )
            .await;
        let thread = launched["threadId"].as_str().unwrap().to_owned();
        super::until_provider_turn(&f, &thread).await;
        let send = json!({"threadId": thread, "message": "steered", "mode": mode,
            "clientRequestId": format!("steer-{mode}")});
        let sent = c.ok("conn_thread_send", send.clone()).await;
        assert_eq!(
            (sent["delivery"].as_str(), sent["runId"].as_str()),
            (Some("steered"), launched["runId"].as_str()),
            "{mode}: {sent}"
        );
        // A retry after the turn ended replays the first send (T3's `hasReceipt`).
        let ended = c
            .ok(
                "conn_thread_wait",
                json!({"threadId": thread, "runId": sent["runId"], "timeoutMs": 10_000}),
            )
            .await;
        assert_eq!(ended["status"], "completed", "{mode}: {ended}");
        let again = c.ok("conn_thread_send", send).await;
        assert_eq!(
            (again["messageId"].as_str(), again["runId"].as_str()),
            (sent["messageId"].as_str(), sent["runId"].as_str()),
            "{mode}: {again}"
        );
    }
}

/// A Claude model as discovery lists it: `efforts` fills its effort select. `None` lists no
/// options (a legacy descriptor); `Some(&[])` lists an empty select.
fn claude_model(slug: &str, efforts: Option<&[&str]>) -> Value {
    let mut model = json!({"slug": slug, "name": slug, "isCustom": true});
    if let Some(efforts) = efforts {
        let choices: Vec<Value> = efforts
            .iter()
            .map(|e| json!({"id": e, "label": e}))
            .collect();
        model["capabilities"] = json!({"optionDescriptors": [{
            "id": "effort", "label": "Effort", "type": "select", "options": choices,
        }]});
    }
    model
}

/// The custom Claude instance the Station runs; its slug is no driver name.
const CLAUDE: &str = "claude-research";
/// A Codex instance on the same Station, for the driver control.
const CODEX: &str = "codex-west";

/// The index of each fake provider in [`Station`]'s `sessions` and `calls`.
const CLAUDE_PROVIDER: usize = 0;
const CODEX_PROVIDER: usize = 1;

/// A custom Codex model as discovery lists it: `efforts` fills its `reasoningEffort` select.
fn codex_model(slug: &str, efforts: &[&str]) -> Value {
    let choices: Vec<Value> = efforts
        .iter()
        .map(|e| json!({"id": e, "label": e}))
        .collect();
    json!({"slug": slug, "name": slug, "isCustom": true, "capabilities": {"optionDescriptors": [{
        "id": "reasoningEffort", "label": "Reasoning", "type": "select", "options": choices,
    }]}})
}

/// A Station with a ready custom Claude instance and a Codex instance on isolated fake
/// providers. `claude` and `codex` are the instances' live model listings: a test changes
/// them as discovery would.
struct Station {
    f: Fixture,
    claude: Arc<std::sync::Mutex<Vec<Value>>>,
    codex: Arc<std::sync::Mutex<Vec<Value>>>,
    /// Fields merged into each instance's listing entry beside `models`, such as `version`
    /// and `updateRequiredModels`, indexed as [`CLAUDE_PROVIDER`] and [`CODEX_PROVIDER`].
    extra: Vec<Arc<std::sync::Mutex<Value>>>,
    sessions: Vec<Arc<std::sync::atomic::AtomicUsize>>,
    calls: Vec<Arc<std::sync::Mutex<Vec<String>>>>,
}

fn station(name: &str, claude: Vec<Value>, codex: Vec<Value>) -> Station {
    let claude = Arc::new(std::sync::Mutex::new(claude));
    let codex = Arc::new(std::sync::Mutex::new(codex));
    let claude_provider = FakeProvider::new(CLAUDE);
    let codex_provider = FakeProvider::new(CODEX).with_driver("codex");
    let sessions = vec![
        claude_provider.sessions.clone(),
        codex_provider.sessions.clone(),
    ];
    let calls = vec![claude_provider.calls.clone(), codex_provider.calls.clone()];
    let listed_claude = claude.clone();
    let listed_codex = codex.clone();
    let extra = vec![
        Arc::new(std::sync::Mutex::new(json!({}))),
        Arc::new(std::sync::Mutex::new(json!({}))),
    ];
    let listed_extra = extra.clone();
    let merged = move |i: usize, mut entry: Value| {
        if let Some(fields) = listed_extra[i].lock().unwrap().as_object() {
            for (k, v) in fields {
                entry[k] = v.clone();
            }
        }
        entry
    };
    let f = fixture_listing(
        name,
        None,
        vec![Arc::new(claude_provider), Arc::new(codex_provider)],
        Arc::new(move || {
            vec![
                merged(
                    CLAUDE_PROVIDER,
                    listing(
                        CLAUDE,
                        "claudeAgent",
                        "authenticated",
                        json!(listed_claude.lock().unwrap().clone()),
                    ),
                ),
                merged(
                    CODEX_PROVIDER,
                    listing(
                        CODEX,
                        "codex",
                        "authenticated",
                        json!(listed_codex.lock().unwrap().clone()),
                    ),
                ),
            ]
        }),
        None,
        None,
    );
    Station {
        f,
        claude,
        codex,
        extra,
        sessions,
        calls,
    }
}

/// What a thread and the providers hold: its messages and runs, provider sessions opened, and
/// turns started.
#[derive(Debug, PartialEq)]
struct Work {
    messages: usize,
    runs: usize,
    sessions: usize,
    starts: usize,
}

impl Station {
    async fn work(&self, thread: &str) -> Work {
        self.work_on(thread, &[CLAUDE_PROVIDER, CODEX_PROVIDER])
            .await
    }

    /// As [`Self::work`], counting only the sessions and turns of the `providers` given.
    async fn work_on(&self, thread: &str, providers: &[usize]) -> Work {
        let p = projection(&self.f, thread).await;
        let count = |key: &str| p[key].as_array().map_or(0, Vec::len);
        Work {
            messages: count("messages"),
            runs: count("runs"),
            sessions: providers
                .iter()
                .map(|&i| self.sessions[i].load(std::sync::atomic::Ordering::SeqCst))
                .sum(),
            starts: providers
                .iter()
                .flat_map(|&i| self.calls[i].lock().unwrap().clone())
                .filter(|call| call.starts_with("start "))
                .count(),
        }
    }

    /// The effort choices `orchestrator_capabilities` offers for `model` on `instance`.
    async fn advertised_efforts(&self, c: &mut Client<'_>, instance: &str, model: &str) -> Value {
        self.advertised(c, instance, model, "effort").await
    }

    /// The `option` choices `orchestrator_capabilities` offers for `model` on `instance`.
    async fn advertised(
        &self,
        c: &mut Client<'_>,
        instance: &str,
        model: &str,
        option: &str,
    ) -> Value {
        let listed = c.ok("orchestrator_capabilities", json!({})).await;
        let provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["providerInstanceId"] == instance)
            .unwrap_or_else(|| panic!("{instance} is not offered: {listed}"))
            .clone();
        let model = provider["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == model)
            .unwrap_or_else(|| panic!("{model} is not offered: {provider}"))
            .clone();
        model["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["id"] == option)
            .map_or(Value::Null, |o| o["values"].clone())
    }
}

/// A thread launched without a message, as Orbit opens a Task's thread before its prompt.
async fn idle_launch(c: &mut Client<'_>, key: &str, selection: Value) -> String {
    let launched = c
        .ok(
            "conn_thread_launch",
            json!({"projectId": project_id(), "title": key, "clientRequestId": key,
                "modelSelection": selection}),
        )
        .await;
    assert!(launched["runId"].is_null(), "{launched}");
    launched["threadId"].as_str().unwrap().to_owned()
}

/// The first prompt as the Task relay sends it: a queued send under the launch's request ID.
fn first_send(thread: &str, key: &str) -> Value {
    json!({"threadId": thread, "message": "hello", "mode": "queue", "clientRequestId": key})
}

async fn completed(c: &mut Client<'_>, thread: &str, run: &Value) {
    let waited = c
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "runId": run, "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(waited["status"], "completed", "{waited}");
}

/// A send's MCP reply. A success here is the stale selection starting work: the failure names the
/// run and the provider start it made.
async fn refused(s: &Station, c: &mut Client<'_>, send: &Value) -> (String, String) {
    let reply = c
        .request(
            "tools/call",
            json!({"name": "conn_thread_send", "arguments": send}),
        )
        .await;
    let result = &reply["result"];
    if result["isError"] != true {
        let sent = &result["structuredContent"];
        let thread = sent["threadId"].as_str().unwrap_or_default();
        // Bounded: the fake provider ends an echo turn at once.
        let waited = c
            .ok(
                "conn_thread_wait",
                json!({"threadId": thread, "runId": sent["runId"], "timeoutMs": 10_000}),
            )
            .await;
        let p = projection(&s.f, thread).await;
        panic!(
            "the stale selection was sent: {sent}\nrun: {waited}\nruns: {}\nwork: {:?}\nprovider calls: {:?}",
            p["runs"],
            s.work(thread).await,
            s.calls
                .iter()
                .map(|calls| calls.lock().unwrap().clone())
                .collect::<Vec<_>>()
        );
    }
    let failure: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
        .unwrap_or_else(|_| panic!("{reply}"));
    (
        failure["code"].as_str().unwrap_or_default().to_owned(),
        failure["message"].as_str().unwrap_or_default().to_owned(),
    )
}

/// Orbit opens a Claude thread at `high` and sends its first prompt later. Between the two the
/// model stops offering `high`: the first queued send is refused before any work starts, names
/// the instance, the model, the refused effort and what remains, and keeps its request ID. After
/// the caller corrects the selection, the same send starts one run; its replay returns that
/// run even when the choices change again.
#[tokio::test(flavor = "current_thread")]
async fn first_queued_send_rechecks_claude_effort() {
    let model = "claude-opus-5-5";
    let s = station(
        "send-effort",
        vec![claude_model(model, Some(&["low", "medium", "high"]))],
        vec![],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let key = "task-first-prompt";
    let high = json!({"instanceId": CLAUDE, "model": model,
        "options": [{"id": "effort", "value": "high"}]});
    let thread = idle_launch(&mut c, key, high.clone()).await;
    let idle = Work {
        messages: 0,
        runs: 0,
        sessions: 0,
        starts: 0,
    };
    assert_eq!(s.work(&thread).await, idle);

    *s.claude.lock().unwrap() = vec![claude_model(model, Some(&["low", "medium"]))];
    assert_eq!(
        s.advertised_efforts(&mut c, CLAUDE, model).await,
        json!(["low", "medium"])
    );

    // The relay's send, then its unchanged retry: the same refusal, and nothing started.
    let send = first_send(&thread, key);
    let first = refused(&s, &mut c, &send).await;
    let (code, message) = &first;
    assert_eq!(code, "invalid_request", "{message}");
    for part in [
        CLAUDE,
        model,
        "\"high\"",
        "low, medium",
        "conn_thread_configure",
        "retry",
    ] {
        assert!(message.contains(part), "{part} missing: {message}");
    }
    assert_eq!(refused(&s, &mut c, &send).await, first);
    assert_eq!(s.work(&thread).await, idle);
    assert_eq!(
        projection(&s.f, &thread).await["thread"]["modelSelection"],
        high
    );

    // The caller corrects the effort on the idle thread, then retries the same send. The
    // configure call runs under its own command ID, which the tool makes for each call.
    let medium = json!({"instanceId": CLAUDE, "model": model,
        "options": [{"id": "effort", "value": "medium"}]});
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread, "modelSelection": medium}),
    )
    .await;
    let saved = c
        .ok("conn_thread_configure", json!({"threadId": thread}))
        .await;
    assert_eq!(saved["modelSelection"], medium);
    let sent = c.ok("conn_thread_send", send.clone()).await;
    completed(&mut c, &thread, &sent["runId"]).await;
    let p = projection(&s.f, &thread).await;
    let runs = p["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["id"], sent["runId"]);
    assert_eq!(runs[0]["status"], "completed");
    assert_eq!(runs[0]["modelSelection"], medium);
    // The prompt and the fake provider's echo.
    let started = Work {
        messages: 2,
        runs: 1,
        sessions: 1,
        starts: 1,
    };
    assert_eq!(s.work(&thread).await, started);

    // A replay returns the accepted send, though `medium` is gone now.
    *s.claude.lock().unwrap() = vec![claude_model(model, Some(&["low"]))];
    assert_eq!(
        s.advertised_efforts(&mut c, CLAUDE, model).await,
        json!(["low"])
    );
    let again = c.ok("conn_thread_send", send).await;
    assert_eq!(
        (&again["messageId"], &again["runId"]),
        (&sent["messageId"], &sent["runId"]),
        "{again}"
    );
    assert_eq!(s.work(&thread).await, started);
    let p = projection(&s.f, &thread).await;
    assert_eq!(p["runs"][0]["modelSelection"], medium);
}

/// Only a saved, ranked Claude effort the listed model no longer offers stops a first send.
/// Every other first send, and a later turn, starts as before.
#[tokio::test(flavor = "current_thread")]
async fn first_queued_send_keeps_other_selections() {
    let all = ["low", "medium", "high", "xhigh", "max"];
    let s = station(
        "send-effort-controls",
        vec![
            claude_model("ranked", Some(&all)),
            claude_model("custom", Some(&["medium", "deep-think", "ultracode"])),
            claude_model("legacy", None),
            claude_model("empty", Some(&[])),
            claude_model("unlisted", Some(&all)),
        ],
        // A Codex select that names Claude's effort id: only the driver tells it apart.
        vec![claude_model("codex-model", Some(&["low", "medium"]))],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let claude = |model: &str, effort: Option<&str>| {
        let mut selection = json!({"instanceId": CLAUDE, "model": model});
        if let Some(effort) = effort {
            selection["options"] = json!([{"id": "effort", "value": effort}]);
        }
        selection
    };
    let cases = [
        ("supported", claude("ranked", Some("medium"))),
        ("omitted", claude("ranked", None)),
        ("unranked-custom", claude("custom", Some("deep-think"))),
        ("legacy-ultracode", claude("custom", Some("ultracode"))),
        ("legacy-descriptor", claude("legacy", Some("high"))),
        ("empty-descriptor", claude("empty", Some("high"))),
        ("unlisted-model", claude("unlisted", Some("high"))),
        (
            "codex",
            json!({"instanceId": CODEX, "model": "codex-model",
                "options": [{"id": "effort", "value": "high"}]}),
        ),
    ];
    let mut threads = Vec::new();
    for (key, selection) in &cases {
        threads.push(idle_launch(&mut c, key, selection.clone()).await);
    }
    // A later turn: the thread's first run went out while `high` was offered.
    let later = c
        .ok(
            "conn_thread_launch",
            json!({"projectId": project_id(), "title": "later", "message": "first",
                "clientRequestId": "later", "modelSelection": claude("ranked", Some("high"))}),
        )
        .await;
    let later_thread = later["threadId"].as_str().unwrap().to_owned();
    completed(&mut c, &later_thread, &later["runId"]).await;

    // Discovery changes: no ranked effort but medium remains, no custom ID, a non-select
    // effort, no listed `unlisted` model, and a Codex select that lacks `high`.
    let boolean = json!({"slug": "legacy", "name": "legacy", "isCustom": true,
        "capabilities": {"optionDescriptors": [{"id": "effort", "label": "Effort", "type": "boolean"}]}});
    *s.claude.lock().unwrap() = vec![
        claude_model("ranked", Some(&["medium"])),
        claude_model("custom", Some(&["medium"])),
        boolean,
        claude_model("empty", Some(&[])),
    ];
    for ((key, selection), thread) in cases.iter().zip(&threads) {
        let sent = c.ok("conn_thread_send", first_send(thread, key)).await;
        completed(&mut c, thread, &sent["runId"]).await;
        let p = projection(&s.f, thread).await;
        assert_eq!(p["runs"].as_array().unwrap().len(), 1, "{key}");
        assert_eq!(p["runs"][0]["modelSelection"], *selection, "{key}");
    }
    let sent = c
        .ok("conn_thread_send", first_send(&later_thread, "later-2"))
        .await;
    completed(&mut c, &later_thread, &sent["runId"]).await;
    assert_eq!(
        projection(&s.f, &later_thread).await["runs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

/// A child that another environment's `delegate_task` opened here meets the engine's admission
/// with the dispatch's own refusal, not a first send's: its saved effort is no longer offered.
#[tokio::test(flavor = "current_thread")]
async fn first_queued_send_leaves_delegated_children() {
    let s = station(
        "send-effort-delegated",
        vec![claude_model("ranked", Some(&["medium", "high"]))],
        vec![],
    );
    let caller = Caller::Client(ClientCaller {
        session_id: "orbit-node".into(),
        max_runtime_mode: Some("full-access"),
        scopes: Some(vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
        ]),
        ..ClientCaller::default()
    });
    let mut c = Client::open(&s.f.service, caller).await;
    let from = json!({"environmentId": "env-peer", "threadId": "parent-there", "title": "P"});
    let child = c
        .ok(
            crate::remote_tasks::DELEGATE_LAUNCH,
            json!({"projectId": project_id(), "title": "child", "delegatedFrom": from,
                "clientRequestId": "child",
                "modelSelection": {"instanceId": CLAUDE, "model": "ranked",
                    "options": [{"id": "effort", "value": "high"}]}}),
        )
        .await;
    let thread = child["threadId"].as_str().unwrap().to_owned();
    assert_eq!(
        projection(&s.f, &thread).await["thread"]["delegatedFrom"],
        from
    );
    *s.claude.lock().unwrap() = vec![claude_model("ranked", Some(&["medium"]))];
    assert_engine_refusal(&mut c, &first_send(&thread, "child")).await;
    assert_eq!(s.work(&thread).await.starts, 0);
}

/// Asserts the engine's admission hook refused `send` with the dispatch's own refusal: an
/// `orchestration_error` that names the refused effort, without a first send's retry wording
/// or `task_refusal`.
async fn assert_engine_refusal(c: &mut Client<'_>, send: &Value) {
    let failure = send_failure(c, send).await.expect("refused");
    assert_eq!(failure["code"], "orchestration_error", "{failure}");
    let message = failure["message"].as_str().unwrap_or_default();
    assert!(message.contains("\"high\""), "{failure}");
    assert!(!message.contains("same clientRequestId"), "{failure}");
    assert!(failure.get("task_refusal").is_none(), "{failure}");
}

/// Orbit opens a Codex thread at `high` and sends its first prompt later. Between the two the
/// model stops offering `high`: the first queued send is refused before any work starts, names
/// the instance, the model, the refused effort and what remains, and keeps its request ID. After
/// the caller corrects the selection, the same send starts one run; its replay returns that
/// run even when the choices change again. A nonstandard effort ID is checked the same way.
#[tokio::test(flavor = "current_thread")]
async fn first_queued_send_rechecks_codex_effort() {
    let model = "gpt-research-7";
    let tuned = "gpt-tuned-2";
    let s = station(
        "send-codex-effort",
        vec![],
        vec![
            codex_model(model, &["low", "medium", "high"]),
            codex_model(tuned, &["standard", "persistent"]),
        ],
    );
    let codex = [CODEX_PROVIDER];
    let mut c = Client::open(&s.f.service, client(true)).await;
    let key = "task-codex-first-prompt";
    let effort = |value: &str| {
        json!({"instanceId": CODEX, "model": model,
            "options": [{"id": "reasoningEffort", "value": value}]})
    };
    let high = effort("high");
    let thread = idle_launch(&mut c, key, high.clone()).await;
    let idle = Work {
        messages: 0,
        runs: 0,
        sessions: 0,
        starts: 0,
    };
    assert_eq!(s.work_on(&thread, &codex).await, idle);
    assert_eq!(
        projection(&s.f, &thread).await["thread"]["modelSelection"],
        high
    );

    s.codex.lock().unwrap()[0] = codex_model(model, &["low", "medium"]);
    assert_eq!(
        s.advertised(&mut c, CODEX, model, "reasoningEffort").await,
        json!(["low", "medium"])
    );

    // The relay's send, then its unchanged retry: the same refusal, and nothing started.
    let send = first_send(&thread, key);
    let first = refused(&s, &mut c, &send).await;
    let (code, message) = &first;
    assert_eq!(code, "invalid_request", "{message}");
    for part in [
        CODEX,
        model,
        "reasoningEffort \"high\"",
        "Choose one of: low, medium.",
        "conn_thread_configure",
        "retry this send with the same clientRequestId",
    ] {
        assert!(message.contains(part), "{part} missing: {message}");
    }
    assert_eq!(refused(&s, &mut c, &send).await, first);
    assert_eq!(s.work_on(&thread, &codex).await, idle);
    assert_eq!(s.work(&thread).await, idle);
    assert_eq!(
        projection(&s.f, &thread).await["thread"]["modelSelection"],
        high
    );

    // The caller corrects the effort on the idle thread, then retries the same send. The
    // configure call runs under its own command ID, which the tool makes for each call.
    let medium = effort("medium");
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread, "modelSelection": medium}),
    )
    .await;
    let saved = c
        .ok("conn_thread_configure", json!({"threadId": thread}))
        .await;
    assert_eq!(saved["modelSelection"], medium);
    let sent = c.ok("conn_thread_send", send.clone()).await;
    completed(&mut c, &thread, &sent["runId"]).await;
    let p = projection(&s.f, &thread).await;
    let runs = p["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["id"], sent["runId"]);
    assert_eq!(runs[0]["status"], "completed");
    assert_eq!(runs[0]["modelSelection"], medium);
    assert_eq!(p["thread"]["modelSelection"], medium);
    let run = sent["runId"].as_str().unwrap();
    let starts: Vec<String> = s.calls[CODEX_PROVIDER]
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.starts_with("start "))
        .cloned()
        .collect();
    assert_eq!(starts, [format!("start {run}")]);
    // The prompt and the fake provider's echo.
    let started = Work {
        messages: 2,
        runs: 1,
        sessions: 1,
        starts: 1,
    };
    assert_eq!(s.work_on(&thread, &codex).await, started);
    assert_eq!(s.work(&thread).await, started);

    // A replay returns the accepted send, though `medium` is gone now.
    s.codex.lock().unwrap()[0] = codex_model(model, &["low"]);
    assert_eq!(
        s.advertised(&mut c, CODEX, model, "reasoningEffort").await,
        json!(["low"])
    );
    let again = c.ok("conn_thread_send", send).await;
    assert_eq!(
        (&again["messageId"], &again["runId"]),
        (&sent["messageId"], &sent["runId"]),
        "{again}"
    );
    assert_eq!(s.work_on(&thread, &codex).await, started);
    let p = projection(&s.f, &thread).await;
    assert_eq!(p["runs"][0]["modelSelection"], medium);

    // A nonstandard effort the model advertised is stored as given, and checked as any other
    // once the model stops offering it. The launch passes an option map.
    let key = "task-codex-persistent";
    let persistent = idle_launch(
        &mut c,
        key,
        json!({"instanceId": CODEX, "model": tuned,
            "options": {"reasoningEffort": "persistent"}}),
    )
    .await;
    assert_eq!(
        projection(&s.f, &persistent).await["thread"]["modelSelection"],
        json!({"instanceId": CODEX, "model": tuned,
            "options": [{"id": "reasoningEffort", "value": "persistent"}]})
    );
    s.codex.lock().unwrap()[1] = codex_model(tuned, &["standard"]);
    let (code, message) = refused(&s, &mut c, &first_send(&persistent, key)).await;
    assert_eq!(code, "invalid_request", "{message}");
    for part in [
        tuned,
        "\"persistent\"",
        "Choose one of: standard.",
        "conn_thread_configure",
    ] {
        assert!(message.contains(part), "{part} missing: {message}");
    }
    // The provider counters are the Station's: they still hold only the first thread's work.
    assert_eq!(
        s.work_on(&persistent, &codex).await,
        Work {
            messages: 0,
            runs: 0,
            ..started
        }
    );
}

/// A first queued send words a refused Codex effort for a task; other Codex selections and a
/// later turn start as before. The engine refuses the stale effort for other modes,
/// maintenance commands and a fresh context too, with the dispatch's own refusal.
#[tokio::test(flavor = "current_thread")]
async fn first_queued_send_keeps_other_codex_selections() {
    let all = ["low", "medium", "high"];
    let legacy = json!({"slug": "legacy", "name": "legacy", "isCustom": true});
    let boolean = json!({"slug": "boolean", "name": "boolean", "isCustom": true,
        "capabilities": {"optionDescriptors": [
            {"id": "reasoningEffort", "label": "Reasoning", "type": "boolean"}]}});
    let s = station(
        "send-codex-controls",
        // A Claude model whose `reasoningEffort` select lacks `high`: only the driver tells it
        // apart.
        vec![codex_model("claude-model", &["low"])],
        vec![
            codex_model("ranked", &all),
            codex_model("empty", &[]),
            codex_model("unlisted", &all),
            legacy,
            boolean,
        ],
    );
    let codex = |model: &str, options: Option<Value>| {
        let mut selection = json!({"instanceId": CODEX, "model": model});
        if let Some(options) = options {
            selection["options"] = options;
        }
        selection
    };
    let high = || Some(json!([{"id": "reasoningEffort", "value": "high"}]));
    let mut c = Client::open(&s.f.service, client(true)).await;
    // (key, saved selection, the send's own arguments over a queued first send)
    let cases = [
        (
            "supported",
            codex(
                "ranked",
                Some(json!([{"id": "reasoningEffort", "value": "low"}])),
            ),
            json!({}),
        ),
        ("omitted", codex("ranked", None), json!({})),
        (
            "blank",
            codex("ranked", Some(json!({"reasoningEffort": " "}))),
            json!({}),
        ),
        (
            "other-option",
            codex("ranked", Some(json!([{"id": "effort", "value": "high"}]))),
            json!({}),
        ),
        ("legacy-descriptor", codex("legacy", high()), json!({})),
        ("boolean-descriptor", codex("boolean", high()), json!({})),
        ("empty-descriptor", codex("empty", high()), json!({})),
        ("unlisted-model", codex("unlisted", high()), json!({})),
        (
            "claude",
            json!({"instanceId": CLAUDE, "model": "claude-model", "options": high()}),
            json!({}),
        ),
    ];
    let mut threads = Vec::new();
    for (key, selection, _) in &cases {
        threads.push(idle_launch(&mut c, key, selection.clone()).await);
    }
    let compact = idle_launch(&mut c, "compact", codex("ranked", high())).await;
    let logout = idle_launch(&mut c, "logout", codex("ranked", high())).await;
    let auto = idle_launch(&mut c, "auto", codex("ranked", high())).await;
    let fresh = idle_launch(&mut c, "fresh", codex("ranked", high())).await;
    // A later turn: the thread's first run went out while `high` was offered.
    let later = c
        .ok(
            "conn_thread_launch",
            json!({"projectId": project_id(), "title": "later", "message": "first",
                "clientRequestId": "later", "modelSelection": codex("ranked", high())}),
        )
        .await;
    let later_thread = later["threadId"].as_str().unwrap().to_owned();
    completed(&mut c, &later_thread, &later["runId"]).await;

    // Discovery changes: `high` goes from the ranked model and `unlisted` is no longer listed.
    *s.codex.lock().unwrap() = vec![
        codex_model("ranked", &["low", "medium"]),
        codex_model("empty", &[]),
        json!({"slug": "legacy", "name": "legacy", "isCustom": true}),
        json!({"slug": "boolean", "name": "boolean", "isCustom": true,
            "capabilities": {"optionDescriptors": [
                {"id": "reasoningEffort", "label": "Reasoning", "type": "boolean"}]}}),
    ];
    for ((key, _, extra), thread) in cases.iter().zip(&threads) {
        let mut send = first_send(thread, key);
        for (k, v) in extra.as_object().unwrap() {
            send[k] = v.clone();
        }
        let sent = c.ok("conn_thread_send", send).await;
        completed(&mut c, thread, &sent["runId"]).await;
        let p = projection(&s.f, thread).await;
        assert_eq!(p["runs"].as_array().unwrap().len(), 1, "{key}");
    }
    // Other modes, a fresh context and maintenance commands (trimmed and in any case) are not
    // a first queued send: the engine's refusal of the stale effort keeps the dispatch's shape.
    for (thread, send) in [
        (&auto, json!({"mode": "auto"})),
        (&fresh, json!({"freshContext": true})),
        (&compact, json!({"message": " /Compact "})),
        (&logout, json!({"message": "/LOGOUT"})),
    ] {
        let mut args = first_send(thread, &send.to_string());
        for (k, v) in send.as_object().unwrap() {
            args[k] = v.clone();
        }
        assert_engine_refusal(&mut c, &args).await;
    }
    let sent = c
        .ok("conn_thread_send", first_send(&later_thread, "later-2"))
        .await;
    completed(&mut c, &later_thread, &sent["runId"]).await;
    assert_eq!(
        projection(&s.f, &later_thread).await["runs"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

/// A Codex child that another environment's `delegate_task` opened here meets the engine's
/// admission with the dispatch's own refusal: its saved effort is no longer offered.
#[tokio::test(flavor = "current_thread")]
async fn first_queued_send_leaves_delegated_codex_children() {
    let s = station(
        "send-codex-delegated",
        vec![],
        vec![codex_model("ranked", &["medium", "high"])],
    );
    let caller = Caller::Client(ClientCaller {
        session_id: "orbit-node".into(),
        max_runtime_mode: Some("full-access"),
        scopes: Some(vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
        ]),
        ..ClientCaller::default()
    });
    let mut c = Client::open(&s.f.service, caller).await;
    let from = json!({"environmentId": "env-peer", "threadId": "parent-there", "title": "P"});
    let child = c
        .ok(
            crate::remote_tasks::DELEGATE_LAUNCH,
            json!({"projectId": project_id(), "title": "child", "delegatedFrom": from,
                "clientRequestId": "child",
                "modelSelection": {"instanceId": CODEX, "model": "ranked",
                    "options": [{"id": "reasoningEffort", "value": "high"}]}}),
        )
        .await;
    let thread = child["threadId"].as_str().unwrap().to_owned();
    *s.codex.lock().unwrap() = vec![codex_model("ranked", &["medium"])];
    assert_engine_refusal(&mut c, &first_send(&thread, "child")).await;
    assert_eq!(s.work_on(&thread, &[CODEX_PROVIDER]).await.starts, 0);
}

/// The model IDs `orchestrator_capabilities` offers on `instance`.
async fn offered_models(c: &mut Client<'_>, instance: &str) -> Vec<String> {
    let listed = c.ok("orchestrator_capabilities", json!({})).await;
    listed["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["providerInstanceId"] == instance)
        .unwrap_or_else(|| panic!("{instance} is not offered: {listed}"))["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str().map(str::to_owned))
        .collect()
}

/// The thread's provider session records and saved selection, as the Station persists them.
async fn persisted(s: &Station, c: &mut Client<'_>, thread: &str) -> (usize, Value) {
    let rows = projection(&s.f, thread).await["providerSessions"]
        .as_array()
        .map_or(0, Vec::len);
    let saved = c
        .ok("conn_thread_configure", json!({"threadId": thread}))
        .await["modelSelection"]
        .clone();
    (rows, saved)
}

/// Orbit opens a Claude thread on model A and sends its first prompt later. Between the two the
/// instance stops offering A and lists it only as needing a newer Claude Code: the first queued
/// send is refused before any work starts, as a launch of A would be, and says how to choose an
/// available model and retry the same send. After the caller configures model B, the same send
/// starts one run; its replay returns that run even when B needs an update too.
#[tokio::test(flavor = "current_thread")]
async fn first_queued_send_rechecks_claude_model_upgrade() {
    let (a, b) = ("claude-model-a", "claude-model-b");
    let efforts: &[&str] = &["low", "medium", "high"];
    let s = station(
        "send-model-upgrade",
        vec![
            claude_model(a, Some(efforts)),
            claude_model(b, Some(efforts)),
        ],
        vec![],
    );
    let claude = [CLAUDE_PROVIDER];
    let mut c = Client::open(&s.f.service, client(true)).await;
    let key = "task-upgrade-first-prompt";
    let on_a = json!({"instanceId": CLAUDE, "model": a});
    let thread = idle_launch(&mut c, key, on_a.clone()).await;
    let idle = Work {
        messages: 0,
        runs: 0,
        sessions: 0,
        starts: 0,
    };
    assert_eq!(s.work_on(&thread, &claude).await, idle);
    assert_eq!(persisted(&s, &mut c, &thread).await, (0, on_a.clone()));

    // Discovery: A needs Claude Code 2.1.280, the instance runs 2.1.200, and B remains.
    *s.claude.lock().unwrap() = vec![claude_model(b, Some(efforts))];
    *s.extra[CLAUDE_PROVIDER].lock().unwrap() = json!({"version": "2.1.200",
        "updateRequiredModels": [{"slug": a, "minVersion": "2.1.280"}]});
    assert_eq!(offered_models(&mut c, CLAUDE).await, [b]);
    assert_eq!(
        s.extra[CLAUDE_PROVIDER].lock().unwrap()["updateRequiredModels"],
        json!([{"slug": a, "minVersion": "2.1.280"}])
    );

    // The relay's send, then its unchanged retry: the same refusal, and nothing started.
    let send = first_send(&thread, key);
    let first = refused(&s, &mut c, &send).await;
    let (code, message) = &first;
    assert_eq!(code, "invalid_request", "{message}");
    for part in [
        CLAUDE,
        a,
        "requires Claude Code 2.1.280 or newer",
        "orchestrator_capabilities",
        "conn_thread_configure",
        "retry this send with the same clientRequestId",
    ] {
        assert!(message.contains(part), "{part} missing: {message}");
    }
    assert!(!message.contains("retry this launch"), "{message}");
    assert_eq!(refused(&s, &mut c, &send).await, first);
    assert_eq!(s.work_on(&thread, &claude).await, idle);
    assert_eq!(s.work(&thread).await, idle);
    assert_eq!(persisted(&s, &mut c, &thread).await, (0, on_a));

    // The caller chooses B on the idle thread, then retries the same send once.
    let on_b = json!({"instanceId": CLAUDE, "model": b});
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread, "modelSelection": on_b}),
    )
    .await;
    let sent = c.ok("conn_thread_send", send.clone()).await;
    completed(&mut c, &thread, &sent["runId"]).await;
    let p = projection(&s.f, &thread).await;
    let runs = p["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["id"], sent["runId"]);
    assert_eq!(runs[0]["modelSelection"], on_b);
    let run = sent["runId"].as_str().unwrap();
    let starts: Vec<String> = s.calls[CLAUDE_PROVIDER]
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.starts_with("start "))
        .cloned()
        .collect();
    assert_eq!(starts, [format!("start {run}")]);
    let started = Work {
        messages: 2,
        runs: 1,
        sessions: 1,
        starts: 1,
    };
    assert_eq!(s.work_on(&thread, &claude).await, started);
    let rows = persisted(&s, &mut c, &thread).await;
    assert_eq!(rows.1, on_b);

    // B needs an update now too: the replay returns the accepted send and starts nothing.
    *s.claude.lock().unwrap() = vec![];
    *s.extra[CLAUDE_PROVIDER].lock().unwrap() = json!({"version": "2.1.200",
        "updateRequiredModels": [{"slug": a, "minVersion": "2.1.280"},
            {"slug": b, "minVersion": "2.1.300"}]});
    assert!(offered_models(&mut c, CLAUDE).await.is_empty());
    let again = c.ok("conn_thread_send", send).await;
    assert_eq!(
        (&again["messageId"], &again["runId"], &again["threadId"]),
        (&sent["messageId"], &sent["runId"], &sent["threadId"]),
        "{again}"
    );
    assert_eq!(s.work_on(&thread, &claude).await, started);
    assert_eq!(s.work(&thread).await, started);
    assert_eq!(persisted(&s, &mut c, &thread).await, rows);
    let p = projection(&s.f, &thread).await;
    assert_eq!(p["runs"][0]["modelSelection"], on_b);
}

/// Only explicit, consistent upgrade evidence for the exact saved model of a Claude instance
/// stops a first queued send, whatever its effort. An offered model wins, though its effort is
/// still checked; ambiguous evidence, evidence on another instance and another driver's
/// evidence leave the send as before.
#[tokio::test(flavor = "current_thread")]
async fn first_queued_send_upgrade_controls() {
    let efforts: &[&str] = &["low", "medium", "high"];
    let slugs = [
        "required",
        "trimmed",
        "blank",
        "missing",
        "conflicting",
        "elsewhere",
        "overlay",
        "overlay-effort",
        "object",
    ];
    let s = station(
        "send-model-upgrade-controls",
        slugs
            .iter()
            .map(|m| claude_model(m, Some(efforts)))
            .collect(),
        vec![codex_model("codex-gone", &["low"])],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let claude = |model: &str, options: Option<Value>| {
        let mut selection = json!({"instanceId": CLAUDE, "model": model});
        if let Some(options) = options {
            selection["options"] = options;
        }
        selection
    };
    let high = || Some(json!([{"id": "effort", "value": "high"}]));
    // (key, saved selection, refusal text or None when the send starts)
    let cases = [
        (
            "required-omitted",
            claude("required", None),
            Some("requires Claude Code 2.1.280"),
        ),
        (
            "required-explicit",
            claude("required", high()),
            Some("requires Claude Code 2.1.280"),
        ),
        (
            "required-map",
            claude("required", Some(json!({"effort": "low"}))),
            Some("requires Claude Code 2.1.280"),
        ),
        (
            "trimmed",
            claude("trimmed", high()),
            Some("requires Claude Code 2.1.290"),
        ),
        ("blank", claude("blank", high()), None),
        ("missing", claude("missing", None), None),
        ("conflicting", claude("conflicting", high()), None),
        ("other-instance", claude("elsewhere", None), None),
        (
            "other-driver",
            json!({"instanceId": CODEX, "model": "codex-gone"}),
            None,
        ),
        ("overlay-omitted", claude("overlay", None), None),
        ("overlay-explicit", claude("overlay", high()), None),
        (
            "overlay-unsupported-effort",
            claude("overlay-effort", high()),
            Some("does not support effort \"high\""),
        ),
    ];
    let mut threads = Vec::new();
    for (key, selection, _) in &cases {
        threads.push(idle_launch(&mut c, key, selection.clone()).await);
    }
    let object = idle_launch(&mut c, "object", claude("object", None)).await;

    // Discovery: only the overlays stay offered, `overlay-effort` without `high`; evidence
    // names every model, some of it ambiguous, and some on the wrong instance or driver.
    *s.claude.lock().unwrap() = vec![
        claude_model("overlay", Some(efforts)),
        claude_model("overlay-effort", Some(&["low", "medium"])),
    ];
    *s.codex.lock().unwrap() = vec![];
    *s.extra[CLAUDE_PROVIDER].lock().unwrap() = json!({"updateRequiredModels": [
        {"slug": "required", "minVersion": "2.1.280"},
        {"slug": "trimmed", "minVersion": " 2.1.290 "},
        {"slug": "trimmed", "minVersion": "2.1.290"},
        {"slug": "blank", "minVersion": " "},
        {"slug": "missing"},
        {"slug": "conflicting", "minVersion": "2.1.280"},
        {"slug": "conflicting", "minVersion": "2.1.281"},
        {"slug": "overlay", "minVersion": "2.1.280"},
        {"slug": "overlay-effort", "minVersion": "2.1.280"},
        {"slug": "object", "minVersion": "2.1.280"},
    ]});
    *s.extra[CODEX_PROVIDER].lock().unwrap() = json!({"updateRequiredModels": [
        {"slug": "elsewhere", "minVersion": "2.1.280"},
        {"slug": "codex-gone", "minVersion": "0.200.0"},
    ]});
    for ((key, selection, refusal), thread) in cases.iter().zip(&threads) {
        let send = first_send(thread, key);
        if let Some(part) = refusal {
            let first = refused(&s, &mut c, &send).await;
            let (code, message) = &first;
            assert_eq!(code, "invalid_request", "{key}: {message}");
            assert!(message.contains(part), "{key}: {part} missing: {message}");
            assert!(
                message.contains("conn_thread_configure"),
                "{key}: {message}"
            );
            assert!(!message.contains("retry this launch"), "{key}: {message}");
            assert_eq!(refused(&s, &mut c, &send).await, first, "{key}");
            let p = projection(&s.f, thread).await;
            assert_eq!(p["runs"].as_array().map_or(0, Vec::len), 0, "{key}");
            assert_eq!(p["messages"].as_array().map_or(0, Vec::len), 0, "{key}");
            assert_eq!(p["thread"]["modelSelection"]["model"], selection["model"]);
        } else {
            let sent = c.ok("conn_thread_send", send).await;
            completed(&mut c, thread, &sent["runId"]).await;
            let p = projection(&s.f, thread).await;
            assert_eq!(p["runs"].as_array().unwrap().len(), 1, "{key}");
            assert_eq!(p["runs"][0]["modelSelection"]["model"], selection["model"]);
        }
    }

    // A list that is not an array is no evidence.
    *s.extra[CLAUDE_PROVIDER].lock().unwrap() = json!({"updateRequiredModels":
        {"slug": "object", "minVersion": "2.1.280"}});
    let sent = c
        .ok("conn_thread_send", first_send(&object, "object"))
        .await;
    completed(&mut c, &object, &sent["runId"]).await;
}

/// A synthetic private marker in model slugs and prompts: it may not reach `task_refusal`.
const PRIVATE_MARKER: &str = "private-marker-51d0e2";

/// A send's serialized failure, or `None` when it was accepted.
async fn send_failure(c: &mut Client<'_>, send: &Value) -> Option<Value> {
    let reply = c
        .request(
            "tools/call",
            json!({"name": "conn_thread_send", "arguments": send}),
        )
        .await;
    let result = &reply["result"];
    (result["isError"] == true)
        .then(|| serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap())
}

/// Asserts a refused first send keeps the legacy `code` and `message` and adds `task_refusal`
/// with the `expected` code and safe, fixed text.
fn assert_task_refusal(failure: &Value, expected: &str) {
    assert_eq!(failure["_tag"], "OrchestratorMcpFailure", "{failure}");
    assert_eq!(failure["code"], "invalid_request", "{failure}");
    assert!(
        failure["message"]
            .as_str()
            .is_some_and(|m| m.contains("same clientRequestId")),
        "{failure}"
    );
    let refusal = &failure["task_refusal"];
    assert!(refusal.is_object(), "task_refusal missing: {failure}");
    assert_eq!(refusal["code"], expected, "{failure}");
    assert_eq!(refusal.as_object().unwrap().len(), 2, "{refusal}");
    let text = refusal["message"].as_str().unwrap_or_default();
    assert!(!text.trim().is_empty() && text.len() <= 512, "{refusal}");
    assert!(!text.chars().any(char::is_control), "{refusal}");
    let serialized = refusal.to_string().to_lowercase();
    for private in [
        PRIVATE_MARKER,
        CLAUDE,
        CODEX,
        "\"high\"",
        "2.1.280",
        "hello",
    ] {
        assert!(!serialized.contains(private), "{private} leaked: {refusal}");
    }
}

fn high(instance: &str, model: &str, id: &str) -> Value {
    json!({"instanceId": instance, "model": model, "options": [{"id": id, "value": "high"}]})
}

/// A Station whose Claude instance lists an effort model and an older model, and whose Codex
/// instance lists one model, each at low, medium and high; every name holds the private
/// marker. Returns it with the three models.
fn refusal_station(name: &str) -> (Station, [String; 3]) {
    let models = [
        format!("claude-{PRIVATE_MARKER}"),
        format!("claude-old-{PRIVATE_MARKER}"),
        format!("gpt-{PRIVATE_MARKER}"),
    ];
    let efforts: &[&str] = &["low", "medium", "high"];
    let s = station(
        name,
        vec![
            claude_model(&models[0], Some(efforts)),
            claude_model(&models[1], Some(efforts)),
        ],
        vec![codex_model(&models[2], efforts)],
    );
    (s, models)
}

/// Discovery after the idle launches: `high` is gone from both effort models, and the older
/// Claude model needs Claude Code 2.1.280.
fn tighten(s: &Station, models: &[String; 3]) {
    *s.claude.lock().unwrap() = vec![claude_model(&models[0], Some(&["low", "medium"]))];
    *s.extra[CLAUDE_PROVIDER].lock().unwrap() = json!({"version": "2.1.200",
        "updateRequiredModels": [{"slug": models[1], "minVersion": "2.1.280"}]});
    s.codex.lock().unwrap()[0] = codex_model(&models[2], &["low", "medium"]);
}

/// Launches an idle thread on `selection`, tightens discovery, and sends its first queued
/// prompt twice: both are refused with the same `expected` task refusal, and the thread stays
/// idle with no message, run, session or turn.
async fn assert_first_send_refused(name: &str, pick: usize, expected: &str) {
    let (s, models) = refusal_station(name);
    let mut c = Client::open(&s.f.service, client(true)).await;
    let selection = match pick {
        0 => high(CLAUDE, &models[0], "effort"),
        1 => json!({"instanceId": CLAUDE, "model": models[1]}),
        _ => high(CODEX, &models[2], "reasoningEffort"),
    };
    let thread = idle_launch(&mut c, name, selection).await;
    tighten(&s, &models);
    let mut send = first_send(&thread, name);
    send["message"] = json!(format!("hello {PRIVATE_MARKER}"));
    let first = send_failure(&mut c, &send)
        .await
        .unwrap_or_else(|| panic!("{name}: the stale selection was sent"));
    assert_task_refusal(&first, expected);
    assert_eq!(send_failure(&mut c, &send).await, Some(first), "{name}");
    let idle = Work {
        messages: 0,
        runs: 0,
        sessions: 0,
        starts: 0,
    };
    assert_eq!(s.work(&thread).await, idle, "{name}");
}

#[tokio::test(flavor = "current_thread")]
async fn task_safe_refusal_marks_first_send_claude_effort() {
    assert_first_send_refused("refusal-claude-effort", 0, "effort_refused").await;
}

#[tokio::test(flavor = "current_thread")]
async fn task_safe_refusal_marks_first_send_claude_model() {
    assert_first_send_refused("refusal-claude-model", 1, "model_refused").await;
}

#[tokio::test(flavor = "current_thread")]
async fn task_safe_refusal_marks_first_send_codex_effort() {
    assert_first_send_refused("refusal-codex-effort", 2, "effort_refused").await;
}

/// A configure refusal, unrelated send failures and an accepted first send carry no
/// `task_refusal`.
#[tokio::test(flavor = "current_thread")]
async fn task_safe_refusal_leaves_other_sends_unmarked() {
    let (s, models) = refusal_station("refusal-unmarked");
    let mut c = Client::open(&s.f.service, client(true)).await;
    let claude_thread = idle_launch(&mut c, "claude", high(CLAUDE, &models[0], "effort")).await;
    let codex_thread =
        idle_launch(&mut c, "codex", high(CODEX, &models[2], "reasoningEffort")).await;
    tighten(&s, &models);

    let configure =
        |thread: &str, selection: Value| json!({"threadId": thread, "modelSelection": selection});
    for (thread, selection) in [
        (
            &claude_thread,
            json!({"instanceId": CLAUDE, "model": models[0],
            "options": [{"id": "effort", "value": "max"}]}),
        ),
        (&codex_thread, high(CODEX, &models[2], "reasoningEffort")),
    ] {
        let reply = c
            .request(
                "tools/call",
                json!({"name": "conn_thread_configure", "arguments": configure(thread, selection)}),
            )
            .await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let failure: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(failure["code"], "invalid_request", "{failure}");
        assert!(failure.get("task_refusal").is_none(), "{failure}");
    }

    for send in [
        json!({"threadId": "no-such-thread", "message": "hello", "mode": "queue"}),
        json!({"threadId": claude_thread, "message": "hello", "mode": "steer"}),
    ] {
        let failure = send_failure(&mut c, &send).await.expect("refused");
        assert!(failure.get("task_refusal").is_none(), "{send}: {failure}");
    }

    c.ok(
        "conn_thread_configure",
        configure(
            &codex_thread,
            json!({"instanceId": CODEX, "model": models[2],
                "options": [{"id": "reasoningEffort", "value": "medium"}]}),
        ),
    )
    .await;
    let sent = c
        .ok("conn_thread_send", first_send(&codex_thread, "codex"))
        .await;
    assert!(sent.get("task_refusal").is_none(), "{sent}");
    completed(&mut c, &codex_thread, &sent["runId"]).await;
    assert_eq!(s.work(&codex_thread).await.runs, 1);
}
