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

/// A Station with a ready custom Claude instance and a Codex instance on isolated fake
/// providers. `claude` is the Claude instance's live model listing: a test changes it as
/// discovery would. The Codex listing stays `codex`.
struct Station {
    f: Fixture,
    claude: Arc<std::sync::Mutex<Vec<Value>>>,
    sessions: Vec<Arc<std::sync::atomic::AtomicUsize>>,
    calls: Vec<Arc<std::sync::Mutex<Vec<String>>>>,
}

fn station(name: &str, claude: Vec<Value>, codex: Vec<Value>) -> Station {
    let claude = Arc::new(std::sync::Mutex::new(claude));
    let claude_provider = FakeProvider::new(CLAUDE);
    let codex_provider = FakeProvider::new(CODEX).with_driver("codex");
    let sessions = vec![
        claude_provider.sessions.clone(),
        codex_provider.sessions.clone(),
    ];
    let calls = vec![claude_provider.calls.clone(), codex_provider.calls.clone()];
    let listed_claude = claude.clone();
    let f = fixture_listing(
        name,
        None,
        vec![Arc::new(claude_provider), Arc::new(codex_provider)],
        Arc::new(move || {
            vec![
                listing(
                    CLAUDE,
                    "claudeAgent",
                    "authenticated",
                    json!(listed_claude.lock().unwrap().clone()),
                ),
                listing(CODEX, "codex", "authenticated", json!(codex.clone())),
            ]
        }),
        None,
        None,
    );
    Station {
        f,
        claude,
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
        let p = projection(&self.f, thread).await;
        let count = |key: &str| p[key].as_array().map_or(0, Vec::len);
        Work {
            messages: count("messages"),
            runs: count("runs"),
            sessions: self
                .sessions
                .iter()
                .map(|s| s.load(std::sync::atomic::Ordering::SeqCst))
                .sum(),
            starts: self
                .calls
                .iter()
                .flat_map(|calls| calls.lock().unwrap().clone())
                .filter(|call| call.starts_with("start "))
                .count(),
        }
    }

    /// The effort choices `orchestrator_capabilities` offers for `model` on `instance`.
    async fn advertised_efforts(&self, c: &mut Client<'_>, instance: &str, model: &str) -> Value {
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
            .find(|o| o["id"] == "effort")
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

/// A send's MCP reply. A success here is the stale effort starting work: the failure names the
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
            "the stale effort was sent: {sent}\nrun: {waited}\nruns: {}\nwork: {:?}\nprovider calls: {:?}",
            p["runs"],
            s.work(thread).await,
            s.calls[0].lock().unwrap()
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

/// A child that another environment's `delegate_task` opened here keeps its own admission:
/// its first queued send starts even when its saved effort is no longer offered.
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
    let sent = c.ok("conn_thread_send", first_send(&thread, "child")).await;
    completed(&mut c, &thread, &sent["runId"]).await;
    assert_eq!(s.work(&thread).await.starts, 1);
}
