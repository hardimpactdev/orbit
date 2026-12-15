//! `conn_thread_configure` on an idle Codex thread, before its first prompt: a new effort the
//! selected model does not list in the Station's current listing is refused before the
//! selection is saved. Without a provider session the engine applies a selection change at the
//! next turn without asking the provider, so nothing else stops it.

use super::*;

/// A custom Codex instance; its slug is no driver name.
const CODEX: &str = "codex-research";
/// A Claude instance on the same Station, for the driver control.
const CLAUDE: &str = "claude-west";
/// A custom Codex model.
const MODEL: &str = "gpt-custom-7";

/// A Codex model as discovery lists it: `efforts` fills its `reasoningEffort` select, and a
/// `fastMode` toggle sits beside it. `None` lists no options; `Some(&[])` an empty select.
fn codex_model(slug: &str, efforts: Option<&[&str]>) -> Value {
    let mut model = json!({"slug": slug, "name": slug, "isCustom": true});
    if let Some(efforts) = efforts {
        let choices: Vec<Value> = efforts
            .iter()
            .map(|e| json!({"id": e, "label": e}))
            .collect();
        model["capabilities"] = json!({"optionDescriptors": [
            {"id": "reasoningEffort", "label": "Reasoning", "type": "select", "options": choices},
            {"id": "fastMode", "label": "Fast", "type": "boolean"},
        ]});
    }
    model
}

/// A Codex selection on [`CODEX`] with its options as given.
fn codex(model: &str, options: Value) -> Value {
    json!({"instanceId": CODEX, "model": model, "options": options})
}

/// `reasoningEffort` in the option array form.
fn effort(value: &str) -> Value {
    json!([{"id": "reasoningEffort", "value": value}])
}

/// A Station with a ready custom Codex instance and a Claude instance on fake providers. Both
/// listings are live: a test changes them as discovery would.
struct Station {
    f: Fixture,
    codex: Arc<std::sync::Mutex<Vec<Value>>>,
    codex_sessions: Arc<std::sync::atomic::AtomicUsize>,
    codex_calls: Arc<std::sync::Mutex<Vec<String>>>,
}

fn station(name: &str, codex: Vec<Value>, claude: Vec<Value>) -> Station {
    let codex = Arc::new(std::sync::Mutex::new(codex));
    let codex_provider = FakeProvider::new(CODEX).with_driver("codex");
    let claude_provider = FakeProvider::new(CLAUDE);
    let codex_sessions = codex_provider.sessions.clone();
    let codex_calls = codex_provider.calls.clone();
    let listed = codex.clone();
    let f = fixture_listing(
        name,
        None,
        vec![Arc::new(codex_provider), Arc::new(claude_provider)],
        Arc::new(move || {
            vec![
                listing(
                    CODEX,
                    "codex",
                    "authenticated",
                    json!(listed.lock().unwrap().clone()),
                ),
                listing(
                    CLAUDE,
                    "claudeAgent",
                    "authenticated",
                    json!(claude.clone()),
                ),
            ]
        }),
        None,
        None,
    );
    Station {
        f,
        codex,
        codex_sessions,
        codex_calls,
    }
}

/// What a thread and the Codex provider hold: its messages, runs and session rows, sessions
/// the provider opened, and turns it started for this thread's runs.
#[derive(Debug, PartialEq)]
struct Work {
    messages: usize,
    runs: usize,
    session_rows: usize,
    sessions: usize,
    starts: usize,
}

const IDLE: Work = Work {
    messages: 0,
    runs: 0,
    session_rows: 0,
    sessions: 0,
    starts: 0,
};

impl Station {
    async fn projection(&self, thread: &str) -> Value {
        self.f
            .service
            .config
            .engine
            .get_thread_projection(thread.into())
            .await
            .unwrap()
    }

    async fn work(&self, thread: &str) -> Work {
        let p = self.projection(thread).await;
        let count = |key: &str| p[key].as_array().map_or(0, Vec::len);
        let runs: Vec<String> = p["runs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["id"].as_str().map(|id| format!("start {id}")))
            .collect();
        Work {
            messages: count("messages"),
            runs: count("runs"),
            session_rows: count("providerSessions"),
            sessions: self
                .codex_sessions
                .load(std::sync::atomic::Ordering::SeqCst),
            starts: self
                .codex_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| runs.contains(call))
                .count(),
        }
    }

    /// The thread's saved selection, as `conn_thread_configure` reads it.
    async fn saved(&self, c: &mut Client<'_>, thread: &str) -> Value {
        c.ok("conn_thread_configure", json!({"threadId": thread}))
            .await["modelSelection"]
            .clone()
    }

    /// The `reasoningEffort` choices `orchestrator_capabilities` offers for `model` on Codex.
    async fn advertised_efforts(&self, c: &mut Client<'_>, model: &str) -> Value {
        let listed = c.ok("orchestrator_capabilities", json!({})).await;
        let provider = listed["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["providerInstanceId"] == CODEX)
            .unwrap_or_else(|| panic!("{CODEX} is not offered: {listed}"))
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
            .find(|o| o["id"] == "reasoningEffort")
            .map_or(Value::Null, |o| o["values"].clone())
    }

    /// A configure call the test expects to be refused: its code and message. A success here
    /// is the unsupported effort saved: the failure names what the thread now holds.
    async fn refused(&self, c: &mut Client<'_>, args: Value) -> (String, String) {
        let reply = c
            .request(
                "tools/call",
                json!({"name": "conn_thread_configure", "arguments": args}),
            )
            .await;
        let result = &reply["result"];
        if result["isError"] != true {
            let thread = args["threadId"].as_str().unwrap_or_default();
            panic!(
                "the unsupported effort was accepted: {}\nstored selection: {}\nwork: {:?}",
                result["structuredContent"],
                self.saved(c, thread).await,
                self.work(thread).await
            );
        }
        let failure: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
            .unwrap_or_else(|_| panic!("{reply}"));
        (
            failure["code"].as_str().unwrap_or_default().to_owned(),
            failure["message"].as_str().unwrap_or_default().to_owned(),
        )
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

async fn completed(c: &mut Client<'_>, thread: &str, run: &Value) {
    let waited = c
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "runId": run, "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(waited["status"], "completed", "{waited}");
}

/// Orbit opens a Codex thread at `low` while `low`, `medium` and `high` are listed; `high` is
/// then dropped. Configuring `high` on the idle thread is refused twice, alone and with another
/// option beside it, and nothing changes. A listed `medium` is saved and used by the first
/// prompt, whose replay returns the same work after `medium` is dropped too.
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_rejects_unsupported_codex_effort() {
    let s = station(
        "idle-configure-effort",
        vec![codex_model(MODEL, Some(&["low", "medium", "high"]))],
        vec![],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let key = "idle-configure-first-prompt";
    let low = codex(MODEL, effort("low"));
    let thread = idle_launch(&mut c, key, low.clone()).await;
    assert_eq!(s.saved(&mut c, &thread).await, low);
    assert_eq!(s.work(&thread).await, IDLE);

    *s.codex.lock().unwrap() = vec![codex_model(MODEL, Some(&["low", "medium"]))];
    assert_eq!(
        s.advertised_efforts(&mut c, MODEL).await,
        json!(["low", "medium"])
    );

    // Only `threadId` and `modelSelection`, in the option array form.
    let high = json!({"threadId": thread, "modelSelection": codex(MODEL, effort("high"))});
    // The option map form, with a listed `fastMode` the thread does not hold yet.
    let combined = json!({"threadId": thread, "modelSelection": codex(MODEL,
        json!({"reasoningEffort": "high", "fastMode": true}))});
    for args in [high, combined] {
        let (code, message) = s.refused(&mut c, args.clone()).await;
        assert_eq!(code, "invalid_request", "{message}");
        for part in [
            CODEX,
            MODEL,
            "\"high\"",
            "low, medium",
            "orchestrator_capabilities",
            "conn_thread_configure",
            "keeps its saved selection",
        ] {
            assert!(message.contains(part), "{part} missing: {message}");
        }
        // Nothing was saved, and the thread stays idle.
        assert_eq!(s.saved(&mut c, &thread).await, low, "{args}");
        assert_eq!(s.work(&thread).await, IDLE, "{args}");
    }

    // The caller corrects the effort on the same idle thread.
    let medium = codex(MODEL, effort("medium"));
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread, "modelSelection": medium}),
    )
    .await;
    assert_eq!(s.saved(&mut c, &thread).await, medium);
    assert_eq!(s.work(&thread).await, IDLE);

    // The first prompt as the Task relay sends it, under a stable request ID.
    let send = json!({"threadId": thread, "message": "hello", "mode": "queue",
        "clientRequestId": key});
    let sent = c.ok("conn_thread_send", send.clone()).await;
    completed(&mut c, &thread, &sent["runId"]).await;
    let p = s.projection(&thread).await;
    let runs = p["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["id"], sent["runId"]);
    assert_eq!(runs[0]["status"], "completed");
    assert_eq!(runs[0]["modelSelection"], medium);
    assert_eq!(p["thread"]["modelSelection"], medium);
    let started = Work {
        // The prompt and the fake provider's echo.
        messages: 2,
        runs: 1,
        session_rows: 1,
        sessions: 1,
        starts: 1,
    };
    assert_eq!(s.work(&thread).await, started);

    // The replay returns the accepted send, though `medium` is gone now.
    *s.codex.lock().unwrap() = vec![codex_model(MODEL, Some(&["low"]))];
    assert_eq!(s.advertised_efforts(&mut c, MODEL).await, json!(["low"]));
    let again = c.ok("conn_thread_send", send).await;
    assert_eq!(
        (&again["messageId"], &again["runId"]),
        (&sent["messageId"], &sent["runId"]),
        "{again}"
    );
    assert_eq!(s.work(&thread).await, started);
    let p = s.projection(&thread).await;
    assert_eq!(p["runs"][0]["modelSelection"], medium);
}

/// Authorization and the target come first: a caller that may not write the thread, or a
/// thread that does not exist, gets the same answer with an unsupported effort as with a
/// listed one.
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_checks_access_before_effort() {
    let s = station(
        "idle-configure-access",
        vec![codex_model(MODEL, Some(&["low", "medium"]))],
        vec![],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let low = codex(MODEL, effort("low"));
    let thread = idle_launch(&mut c, "idle-access", low.clone()).await;
    let narrow = c
        .ok(
            "conn_thread_launch",
            json!({"projectId": project_id(), "title": "narrow", "clientRequestId": "narrow",
                "message": "hang", "modelSelection": low, "runtimeMode": "approval-required",
                "interactionMode": "plan"}),
        )
        .await["threadId"]
        .as_str()
        .unwrap()
        .to_owned();
    // The narrow thread's agent writes only while its own run is live.
    until_provider_turn(&s.f, &narrow).await;
    let mut reader = Client::open(&s.f.service, client(false)).await;
    let entry =
        s.f.service
            .issue_thread_credential(ThreadCredentialRequest {
                thread_id: narrow.clone(),
                provider_instance_id: CODEX.into(),
                subagent: false,
                preview: false,
                device: false,
            });
    let token = entry.authorization.strip_prefix("Bearer ").unwrap();
    let narrow_agent = Caller::Thread(s.f.service.resolve_thread_token(token).unwrap());
    let mut agent = Client::open(&s.f.service, narrow_agent).await;
    for value in ["high", "medium"] {
        let selection = codex(MODEL, effort(value));
        let args = json!({"threadId": thread, "modelSelection": selection});
        let (code, message) = reader.failure("conn_thread_configure", args.clone()).await;
        assert_eq!(code, "capability_denied", "{value}: {message}");
        let (code, message) = agent.failure("conn_thread_configure", args).await;
        assert_eq!(code, "runtime_mode_escalation_denied", "{value}: {message}");
        let (code, message) = c
            .failure(
                "conn_thread_configure",
                json!({"threadId": "no-such-thread", "modelSelection": selection}),
            )
            .await;
        assert_eq!(code, "thread_not_found", "{value}: {message}");
    }
    assert_eq!(s.saved(&mut c, &thread).await, low);
    // The narrow thread's own run opened the one Codex session.
    assert_eq!(
        s.work(&thread).await,
        Work {
            sessions: 1,
            ..IDLE
        }
    );
}

/// Every other idle configure is saved as given: a listed effort in either form, a listed
/// custom effort, another option beside a listed effort, and every selection the Station has
/// no usable listing evidence for.
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_keeps_other_codex_selections() {
    let s = station(
        "idle-configure-controls",
        vec![
            codex_model(MODEL, Some(&["low", "medium"])),
            codex_model("custom", Some(&["low", "deep-think"])),
            codex_model("legacy", None),
            codex_model("empty", Some(&[])),
            json!({"slug": "toggle", "name": "toggle", "isCustom": true,
                "capabilities": {"optionDescriptors": [
                    {"id": "reasoningEffort", "label": "Reasoning", "type": "boolean"}]}}),
        ],
        // A Claude select that names Codex's effort ID: only the driver tells it apart.
        vec![codex_model("claude-model", Some(&["low"]))],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let cases = [
        ("array", codex(MODEL, effort("medium"))),
        ("map", codex(MODEL, json!({"reasoningEffort": "medium"}))),
        ("custom-effort", codex("custom", effort("deep-think"))),
        (
            "fast-mode",
            codex(
                MODEL,
                json!([{"id": "reasoningEffort", "value": "low"},
                {"id": "fastMode", "value": true}]),
            ),
        ),
        ("omitted", json!({"instanceId": CODEX, "model": MODEL})),
        ("blank", codex(MODEL, effort("  "))),
        (
            "unrelated",
            codex(MODEL, json!([{"id": "fastMode", "value": true}])),
        ),
        ("unlisted-model", codex("unlisted", effort("high"))),
        ("no-descriptor", codex("legacy", effort("high"))),
        ("empty-select", codex("empty", effort("high"))),
        ("non-select", codex("toggle", effort("high"))),
        (
            "other-driver",
            json!({"instanceId": CLAUDE, "model": "claude-model",
                "options": effort("high")}),
        ),
    ];
    for (key, selection) in cases {
        // The engine stores an option map as entries (`normalize_model_selection`).
        let stored = match &selection["options"] {
            Value::Object(map) => {
                let mut stored = selection.clone();
                stored["options"] = map
                    .iter()
                    .map(|(id, value)| json!({"id": id, "value": value}))
                    .collect();
                stored
            }
            _ => selection.clone(),
        };
        let launched = match selection["instanceId"].as_str() {
            Some(CLAUDE) => json!({"instanceId": CLAUDE, "model": "claude-model"}),
            _ => codex(selection["model"].as_str().unwrap(), effort("low")),
        };
        let thread = idle_launch(&mut c, key, launched).await;
        c.ok(
            "conn_thread_configure",
            json!({"threadId": thread, "modelSelection": selection}),
        )
        .await;
        assert_eq!(s.saved(&mut c, &thread).await, stored, "{key}");
        assert_eq!(s.work(&thread).await, IDLE, "{key}");
    }
}

/// A thread that has done work keeps its configure path: a delegated child, and threads with a
/// completed or failed run. Each saves an effort its model no longer lists, as before. The fake
/// provider's `fail` opens a session before its turn fails; a failed run without a session is
/// excluded by the same rule, since any run leaves the idle check (`before_first_prompt`).
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_leaves_threads_with_work() {
    let s = station(
        "idle-configure-exclusions",
        vec![codex_model(MODEL, Some(&["low", "medium", "high"]))],
        vec![],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let low = codex(MODEL, effort("low"));
    let mut threads = Vec::new();
    for (key, message) in [("completed", "first"), ("failed", "fail")] {
        let launched = c
            .ok(
                "conn_thread_launch",
                json!({"projectId": project_id(), "title": key, "clientRequestId": key,
                    "message": message, "modelSelection": low}),
            )
            .await;
        let thread = launched["threadId"].as_str().unwrap().to_owned();
        let waited = c
            .ok(
                "conn_thread_wait",
                json!({"threadId": thread, "runId": launched["runId"], "timeoutMs": 10_000}),
            )
            .await;
        let status = if key == "failed" {
            "failed"
        } else {
            "completed"
        };
        assert_eq!(waited["status"], status, "{key}: {waited}");
        threads.push((key, thread));
    }
    let node = Caller::Client(ClientCaller {
        session_id: "orbit-node".into(),
        max_runtime_mode: Some("full-access"),
        scopes: Some(vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
        ]),
        ..ClientCaller::default()
    });
    let mut node = Client::open(&s.f.service, node).await;
    let from = json!({"environmentId": "env-peer", "threadId": "parent-there", "title": "P"});
    let child = node
        .ok(
            crate::remote_tasks::DELEGATE_LAUNCH,
            json!({"projectId": project_id(), "title": "child", "delegatedFrom": from,
                "clientRequestId": "child", "modelSelection": low}),
        )
        .await;
    let child = child["threadId"].as_str().unwrap().to_owned();
    assert_eq!(s.projection(&child).await["thread"]["delegatedFrom"], from);
    assert_eq!(s.work(&child).await.runs, 0);
    threads.push(("delegated", child));

    *s.codex.lock().unwrap() = vec![codex_model(MODEL, Some(&["low", "medium"]))];
    let high = codex(MODEL, effort("high"));
    for (key, thread) in &threads {
        c.ok(
            "conn_thread_configure",
            json!({"threadId": thread, "modelSelection": high}),
        )
        .await;
        assert_eq!(s.saved(&mut c, thread).await, high, "{key}");
    }
}
