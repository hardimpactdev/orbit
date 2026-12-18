//! `conn_thread_configure` on an idle Codex or Claude thread, before its first prompt: a new
//! effort the selected model does not list in the Station's current listing is refused before
//! the selection is saved. For Claude only a ranked effort is checked. Without a provider session the engine applies a selection change at the
//! next turn without asking the provider, so nothing else stops it.

use super::*;

/// A custom Codex instance; its slug is no driver name.
const CODEX: &str = "codex-research";
/// A custom Claude instance on the same Station; its slug is no driver name either.
const CLAUDE: &str = "claude-west";
/// A custom Codex model.
const MODEL: &str = "gpt-custom-7";
/// A custom Claude model.
const CLAUDE_MODEL: &str = "claude-custom-9";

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

/// A Claude model as discovery lists it: `efforts` fills its `effort` select, and a `thinking`
/// toggle sits beside it; `ultracode` adds the Ultracode toggle. `None` lists no options;
/// `Some(&[])` an empty select.
fn claude_model(slug: &str, efforts: Option<&[&str]>, ultracode: bool) -> Value {
    let mut model = json!({"slug": slug, "name": slug, "isCustom": true});
    if let Some(efforts) = efforts {
        let choices: Vec<Value> = efforts
            .iter()
            .map(|e| json!({"id": e, "label": e}))
            .collect();
        let mut descriptors = vec![
            json!({"id": "effort", "label": "Effort", "type": "select", "options": choices}),
            json!({"id": "thinking", "label": "Thinking", "type": "boolean"}),
        ];
        if ultracode {
            descriptors.push(json!({"id": "ultracode", "label": "Ultracode", "type": "boolean"}));
        }
        model["capabilities"] = json!({"optionDescriptors": descriptors});
    }
    model
}

/// A Claude selection on [`CLAUDE`] with its options as given.
fn claude(model: &str, options: Value) -> Value {
    json!({"instanceId": CLAUDE, "model": model, "options": options})
}

/// `effort` in the option array form.
fn claude_effort(value: &str) -> Value {
    json!([{"id": "effort", "value": value}])
}

/// The engine stores an option map as entries (`normalize_model_selection`).
fn stored(selection: &Value) -> Value {
    match &selection["options"] {
        Value::Object(map) => {
            let mut stored = selection.clone();
            stored["options"] = map
                .iter()
                .map(|(id, value)| json!({"id": id, "value": value}))
                .collect();
            stored
        }
        _ => selection.clone(),
    }
}

/// A Codex selection on [`CODEX`] with its options as given.
fn codex(model: &str, options: Value) -> Value {
    json!({"instanceId": CODEX, "model": model, "options": options})
}

/// `reasoningEffort` in the option array form.
fn effort(value: &str) -> Value {
    json!([{"id": "reasoningEffort", "value": value}])
}

/// A Station with a ready custom Codex instance and a custom Claude instance on fake
/// providers. Both listings are live: a test changes them as discovery would. The Claude
/// entry's `updateRequiredModels` is live too.
struct Station {
    f: Fixture,
    codex: Arc<std::sync::Mutex<Vec<Value>>>,
    codex_sessions: Arc<std::sync::atomic::AtomicUsize>,
    codex_calls: Arc<std::sync::Mutex<Vec<String>>>,
    claude: Arc<std::sync::Mutex<Vec<Value>>>,
    claude_updates: Arc<std::sync::Mutex<Value>>,
    claude_sessions: Arc<std::sync::atomic::AtomicUsize>,
    claude_calls: Arc<std::sync::Mutex<Vec<String>>>,
}

fn station(name: &str, codex: Vec<Value>, claude: Vec<Value>) -> Station {
    let codex = Arc::new(std::sync::Mutex::new(codex));
    let codex_provider = FakeProvider::new(CODEX).with_driver("codex");
    let claude_provider = FakeProvider::new(CLAUDE);
    let codex_sessions = codex_provider.sessions.clone();
    let codex_calls = codex_provider.calls.clone();
    let claude_sessions = claude_provider.sessions.clone();
    let claude_calls = claude_provider.calls.clone();
    let claude = Arc::new(std::sync::Mutex::new(claude));
    let claude_updates = Arc::new(std::sync::Mutex::new(Value::Null));
    let listed = codex.clone();
    let listed_claude = claude.clone();
    let listed_updates = claude_updates.clone();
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
                {
                    let mut entry = listing(
                        CLAUDE,
                        "claudeAgent",
                        "authenticated",
                        json!(listed_claude.lock().unwrap().clone()),
                    );
                    let updates = listed_updates.lock().unwrap().clone();
                    if !updates.is_null() {
                        entry["updateRequiredModels"] = updates;
                    }
                    entry
                },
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
        claude,
        claude_updates,
        claude_sessions,
        claude_calls,
    }
}

/// What a thread and the providers hold: its messages, runs and session rows, sessions each
/// provider opened, and turns each started for this thread's runs.
#[derive(Debug, PartialEq)]
struct Work {
    messages: usize,
    runs: usize,
    session_rows: usize,
    sessions: usize,
    starts: usize,
    claude_sessions: usize,
    claude_starts: usize,
}

const IDLE: Work = Work {
    messages: 0,
    runs: 0,
    session_rows: 0,
    sessions: 0,
    starts: 0,
    claude_sessions: 0,
    claude_starts: 0,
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
        let starts = |calls: &std::sync::Mutex<Vec<String>>| {
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| runs.contains(call))
                .count()
        };
        let load = |n: &std::sync::atomic::AtomicUsize| n.load(std::sync::atomic::Ordering::SeqCst);
        Work {
            messages: count("messages"),
            runs: count("runs"),
            session_rows: count("providerSessions"),
            sessions: load(&self.codex_sessions),
            starts: starts(&self.codex_calls),
            claude_sessions: load(&self.claude_sessions),
            claude_starts: starts(&self.claude_calls),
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
        self.advertised(c, CODEX, model, "reasoningEffort").await
    }

    /// The choices `orchestrator_capabilities` offers for option `option` of `model` on
    /// `instance`.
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
        ..IDLE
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

/// The Claude refusal's text: the instance, model, rejected effort, the alternatives, where to
/// look and how to go on, and that nothing changed.
fn assert_claude_refusal(code: &str, message: &str, model: &str, offered: &str) {
    assert_eq!(code, "invalid_request", "{message}");
    for part in [
        CLAUDE,
        model,
        "\"high\"",
        offered,
        "orchestrator_capabilities",
        "conn_thread_configure",
        "keeps its saved selection",
        "unchanged",
    ] {
        assert!(message.contains(part), "{part} missing: {message}");
    }
}

/// Orbit opens a Claude thread at `low` while `low`, `medium` and `high` are listed; `high` is
/// then dropped. Configuring `high` on the idle thread is refused twice, alone and in the map
/// form with a listed `thinking` beside it, and nothing changes. A listed `medium` is saved and
/// used by the first prompt, whose replay returns the same work after `medium` is dropped too.
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_rejects_unsupported_claude_effort() {
    let s = station(
        "idle-configure-claude-effort",
        vec![],
        vec![claude_model(
            CLAUDE_MODEL,
            Some(&["low", "medium", "high"]),
            false,
        )],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let key = "idle-configure-claude-first-prompt";
    let low = claude(CLAUDE_MODEL, claude_effort("low"));
    let thread = idle_launch(&mut c, key, low.clone()).await;
    assert_eq!(s.saved(&mut c, &thread).await, low);
    assert_eq!(s.work(&thread).await, IDLE);

    *s.claude.lock().unwrap() = vec![claude_model(CLAUDE_MODEL, Some(&["low", "medium"]), false)];
    assert_eq!(
        s.advertised(&mut c, CLAUDE, CLAUDE_MODEL, "effort").await,
        json!(["low", "medium"])
    );

    // Only `threadId` and `modelSelection`, in the option array form.
    let high = json!({"threadId": thread,
        "modelSelection": claude(CLAUDE_MODEL, claude_effort("high"))});
    // The option map form, with a listed `thinking` the thread does not hold yet.
    let combined = json!({"threadId": thread, "modelSelection": claude(CLAUDE_MODEL,
        json!({"effort": "high", "thinking": true}))});
    for args in [high, combined] {
        let (code, message) = s.refused(&mut c, args.clone()).await;
        assert_claude_refusal(&code, &message, CLAUDE_MODEL, "low, medium");
        // Nothing was saved, and the thread stays idle.
        assert_eq!(s.saved(&mut c, &thread).await, low, "{args}");
        let p = s.projection(&thread).await;
        assert_eq!(p["thread"]["providerInstanceId"], CLAUDE, "{args}");
        assert_eq!(s.work(&thread).await, IDLE, "{args}");
    }

    // The unrelated option saves beside a listed effort, on a thread of its own.
    let control = idle_launch(&mut c, "idle-claude-thinking", low.clone()).await;
    let thinking = claude(CLAUDE_MODEL, json!({"effort": "low", "thinking": true}));
    c.ok(
        "conn_thread_configure",
        json!({"threadId": control, "modelSelection": thinking}),
    )
    .await;
    assert_eq!(s.saved(&mut c, &control).await, stored(&thinking));
    assert_eq!(s.work(&control).await, IDLE);

    // The caller corrects the effort on the same idle thread.
    let medium = claude(CLAUDE_MODEL, claude_effort("medium"));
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
        claude_sessions: 1,
        claude_starts: 1,
        ..IDLE
    };
    assert_eq!(s.work(&thread).await, started);
    assert_eq!(
        s.claude_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.starts_with("start "))
            .count(),
        1
    );

    // The replay returns the accepted send, though `medium` is gone now.
    *s.claude.lock().unwrap() = vec![claude_model(CLAUDE_MODEL, Some(&["low"]), false)];
    assert_eq!(
        s.advertised(&mut c, CLAUDE, CLAUDE_MODEL, "effort").await,
        json!(["low"])
    );
    let again = c.ok("conn_thread_send", send).await;
    assert_eq!(
        (&again["messageId"], &again["runId"]),
        (&sent["messageId"], &sent["runId"]),
        "{again}"
    );
    assert_eq!(s.work(&thread).await, started);
    let p = s.projection(&thread).await;
    assert_eq!(p["runs"].as_array().map_or(0, Vec::len), 1);
    assert_eq!(p["runs"][0]["modelSelection"], medium);
    assert_eq!(p["thread"]["modelSelection"], medium);
}

/// A switch from an idle Codex thread to Claude is checked against Claude's listing: an effort
/// Claude no longer lists is refused and the thread keeps its Codex instance and selection; a
/// listed one switches.
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_checks_switch_to_claude() {
    let s = station(
        "idle-configure-claude-switch",
        vec![codex_model(MODEL, Some(&["low", "medium"]))],
        vec![claude_model(CLAUDE_MODEL, Some(&["low", "medium"]), false)],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let low = codex(
        MODEL,
        json!([{"id": "reasoningEffort", "value": "low"},
        {"id": "fastMode", "value": true}]),
    );
    let thread = idle_launch(&mut c, "idle-switch", low.clone()).await;
    for options in [
        claude_effort("high"),
        json!({"effort": "high", "thinking": true}),
    ] {
        let args = json!({"threadId": thread, "modelSelection": claude(CLAUDE_MODEL, options)});
        let (code, message) = s.refused(&mut c, args.clone()).await;
        assert_claude_refusal(&code, &message, CLAUDE_MODEL, "low, medium");
        assert_eq!(s.saved(&mut c, &thread).await, low, "{args}");
        let p = s.projection(&thread).await;
        assert_eq!(p["thread"]["providerInstanceId"], CODEX, "{args}");
        assert_eq!(s.work(&thread).await, IDLE, "{args}");
    }
    let medium = claude(CLAUDE_MODEL, claude_effort("medium"));
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread, "modelSelection": medium}),
    )
    .await;
    assert_eq!(s.saved(&mut c, &thread).await, medium);
    let p = s.projection(&thread).await;
    assert_eq!(p["thread"]["providerInstanceId"], CLAUDE);
    assert_eq!(s.work(&thread).await, IDLE);
}

/// The Claude check reads the effort a turn reads: an option map with padded keys and values,
/// and the first `effort` entry of an array. The Ultracode toggle admits no unsupported ranked
/// effort.
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_refuses_claude_effort_forms() {
    let s = station(
        "idle-configure-claude-forms",
        vec![],
        vec![claude_model(CLAUDE_MODEL, Some(&["low", "medium"]), true)],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let low = claude(CLAUDE_MODEL, claude_effort("low"));
    let refused = [
        ("padded-map", json!({" effort ": " high "})),
        (
            "first-entry",
            json!([{"id": "effort", "value": "high"}, {"id": "effort", "value": "medium"}]),
        ),
        (
            "toggle",
            json!([{"id": "effort", "value": "high"}, {"id": "ultracode", "value": true}]),
        ),
    ];
    for (key, options) in refused {
        let thread = idle_launch(&mut c, key, low.clone()).await;
        let args = json!({"threadId": thread, "modelSelection": claude(CLAUDE_MODEL, options)});
        let (code, message) = s.refused(&mut c, args).await;
        assert_claude_refusal(&code, &message, CLAUDE_MODEL, "low, medium");
        assert_eq!(s.saved(&mut c, &thread).await, low, "{key}");
        assert_eq!(s.work(&thread).await, IDLE, "{key}");
    }
    // Every ranked effort is checked.
    for value in ["xhigh", "max"] {
        let thread = idle_launch(&mut c, value, low.clone()).await;
        let args = json!({"threadId": thread,
            "modelSelection": claude(CLAUDE_MODEL, claude_effort(value))});
        let (code, message) = s.refused(&mut c, args).await;
        assert_eq!(code, "invalid_request", "{message}");
        assert!(message.contains(&format!("\"{value}\"")), "{message}");
        assert_eq!(s.saved(&mut c, &thread).await, low, "{value}");
    }
}

/// Every other idle Claude configure is saved as given: listed efforts, a later `effort` entry
/// behind a listed first one, omitted, blank, custom and prompt efforts, Ultracode, unrelated
/// options, unlisted models, and listings without usable choices. A Codex selection that names
/// Claude's effort ID is Codex's to check. An upgrade-only model is the engine's to refuse, with
/// the dispatch's own refusal.
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_keeps_other_claude_selections() {
    let s = station(
        "idle-configure-claude-controls",
        vec![codex_model("codex-model", Some(&["low"]))],
        vec![
            claude_model(CLAUDE_MODEL, Some(&["low", "medium"]), true),
            claude_model("plain", Some(&["low", "medium"]), false),
            claude_model("legacy", None, false),
            claude_model("empty", Some(&[]), false),
            claude_model("blank-ids", Some(&["", "  "]), false),
            json!({"slug": "toggle", "name": "toggle", "isCustom": true,
                "capabilities": {"optionDescriptors": [
                    {"id": "effort", "label": "Effort", "type": "boolean"}]}}),
        ],
    );
    *s.claude_updates.lock().unwrap() =
        json!([{"slug": "claude-next", "name": "Next", "minVersion": "9.9.0"}]);
    let mut c = Client::open(&s.f.service, client(true)).await;
    let cases = [
        ("array", claude(CLAUDE_MODEL, claude_effort("medium"))),
        ("map", claude(CLAUDE_MODEL, json!({" effort ": " medium "}))),
        (
            "first-listed",
            claude(
                CLAUDE_MODEL,
                json!([{"id": "effort", "value": "medium"}, {"id": "effort", "value": "high"}]),
            ),
        ),
        (
            "omitted",
            json!({"instanceId": CLAUDE, "model": CLAUDE_MODEL}),
        ),
        ("blank", claude(CLAUDE_MODEL, claude_effort("  "))),
        (
            "custom-effort",
            claude(CLAUDE_MODEL, claude_effort("deep-think")),
        ),
        (
            "prompt-effort",
            claude(CLAUDE_MODEL, claude_effort("ultrathink")),
        ),
        (
            "legacy-ultracode",
            claude(CLAUDE_MODEL, claude_effort("ultracode")),
        ),
        (
            "ultracode-no-toggle",
            claude("plain", claude_effort("ultracode")),
        ),
        (
            "ultracode-toggle",
            claude(CLAUDE_MODEL, json!([{"id": "ultracode", "value": true}])),
        ),
        (
            "unrelated",
            claude(CLAUDE_MODEL, json!([{"id": "thinking", "value": true}])),
        ),
        ("unlisted-model", claude("unlisted", claude_effort("high"))),
        ("no-descriptor", claude("legacy", claude_effort("high"))),
        ("empty-select", claude("empty", claude_effort("high"))),
        ("blank-choices", claude("blank-ids", claude_effort("high"))),
        ("non-select", claude("toggle", claude_effort("high"))),
        ("other-driver", codex("codex-model", claude_effort("high"))),
    ];
    for (key, selection) in cases {
        let launched = match selection["instanceId"].as_str() {
            Some(CODEX) => codex("codex-model", effort("low")),
            _ => claude("plain", claude_effort("low")),
        };
        let thread = idle_launch(&mut c, key, launched).await;
        c.ok(
            "conn_thread_configure",
            json!({"threadId": thread, "modelSelection": selection}),
        )
        .await;
        let saved = s.saved(&mut c, &thread).await;
        // The engine trims a map's keys and values; compare what the check reads.
        if key == "map" {
            assert_eq!(
                saved,
                claude(CLAUDE_MODEL, claude_effort("medium")),
                "{key}"
            );
        } else {
            assert_eq!(saved, stored(&selection), "{key}");
        }
        assert_eq!(s.work(&thread).await, IDLE, "{key}");
    }

    let launched = claude("plain", claude_effort("low"));
    let thread = idle_launch(&mut c, "upgrade-only", launched.clone()).await;
    let (code, message, marker) = s
        .refused_call(
            &mut c,
            "conn_thread_configure",
            json!({"threadId": thread,
                "modelSelection": claude("claude-next", claude_effort("high"))}),
        )
        .await;
    assert_eq!(code, "orchestration_error", "{message}");
    assert!(message.contains("requires Claude Code 9.9.0"), "{message}");
    assert!(marker.is_null(), "{marker}");
    assert_eq!(s.saved(&mut c, &thread).await, stored(&launched));
    assert_eq!(s.work(&thread).await, IDLE);
}

/// Authorization and the target come first: a caller that may not write the thread, or a
/// thread that does not exist, gets the same answer with an unsupported effort as with a
/// listed one, on Codex and on Claude.
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_checks_access_before_effort() {
    let s = station(
        "idle-configure-access",
        vec![codex_model(MODEL, Some(&["low", "medium"]))],
        vec![claude_model(CLAUDE_MODEL, Some(&["low", "medium"]), false)],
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
    let claude_thread = idle_launch(
        &mut c,
        "idle-access-claude",
        claude(CLAUDE_MODEL, claude_effort("low")),
    )
    .await;
    let selections = [
        (thread.as_str(), codex(MODEL, effort("high"))),
        (thread.as_str(), codex(MODEL, effort("medium"))),
        // Same-instance Claude changes, and switches to Claude.
        (
            claude_thread.as_str(),
            claude(CLAUDE_MODEL, claude_effort("high")),
        ),
        (
            claude_thread.as_str(),
            claude(CLAUDE_MODEL, claude_effort("medium")),
        ),
        (thread.as_str(), claude(CLAUDE_MODEL, claude_effort("high"))),
        (
            thread.as_str(),
            claude(CLAUDE_MODEL, claude_effort("medium")),
        ),
    ];
    for (target, selection) in selections {
        let value = &selection;
        let args = json!({"threadId": target, "modelSelection": selection.clone()});
        let (code, message) = reader.failure("conn_thread_configure", args.clone()).await;
        assert_eq!(code, "capability_denied", "{value}: {message}");
        let (code, message) = agent.failure("conn_thread_configure", args).await;
        assert_eq!(code, "runtime_mode_escalation_denied", "{value}: {message}");
        let (code, message) = c
            .failure(
                "conn_thread_configure",
                json!({"threadId": "no-such-thread", "modelSelection": value}),
            )
            .await;
        assert_eq!(code, "thread_not_found", "{value}: {message}");
    }
    assert_eq!(s.saved(&mut c, &thread).await, low);
    assert_eq!(
        s.saved(&mut c, &claude_thread).await,
        claude(CLAUDE_MODEL, claude_effort("low"))
    );
    // The narrow thread's own run opened the one Codex session.
    for idle in [&thread, &claude_thread] {
        assert_eq!(
            s.work(idle).await,
            Work {
                sessions: 1,
                ..IDLE
            }
        );
    }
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
        let stored = stored(&selection);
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

/// A thread that has done work keeps its configure path, on Codex and on Claude: a delegated
/// child, and threads with a completed or failed run. The engine refuses an effort its model no
/// longer lists with the dispatch's own refusal, and its runs keep the selection they ran with. The fake provider's `fail`
/// opens a session before its turn fails; a failed run without a session is excluded by the
/// same rule, since any run leaves the idle check (`before_first_prompt`).
#[tokio::test(flavor = "current_thread")]
async fn idle_configure_leaves_threads_with_work() {
    let s = station(
        "idle-configure-exclusions",
        vec![codex_model(MODEL, Some(&["low", "medium", "high"]))],
        vec![claude_model(
            CLAUDE_MODEL,
            Some(&["low", "medium", "high"]),
            false,
        )],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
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
    let drivers = [
        (
            "codex",
            codex(MODEL, effort("low")),
            codex(MODEL, effort("high")),
        ),
        (
            "claude",
            claude(CLAUDE_MODEL, claude_effort("low")),
            claude(CLAUDE_MODEL, claude_effort("high")),
        ),
    ];
    let mut threads = Vec::new();
    for (driver, low, high) in &drivers {
        for (kind, message) in [("completed", "first"), ("failed", "fail")] {
            let key = format!("{driver}-{kind}");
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
            assert_eq!(waited["status"], kind, "{key}: {waited}");
            let p = s.projection(&thread).await;
            assert_eq!(
                p["providerSessions"].as_array().map_or(0, Vec::len),
                1,
                "{key}"
            );
            threads.push((key, thread, low.clone(), high.clone(), true));
        }
        let from = json!({"environmentId": "env-peer", "threadId": "parent-there", "title": "P"});
        let key = format!("{driver}-delegated");
        let child = node
            .ok(
                crate::remote_tasks::DELEGATE_LAUNCH,
                json!({"projectId": project_id(), "title": key, "delegatedFrom": from,
                    "clientRequestId": key, "modelSelection": low}),
            )
            .await;
        let child = child["threadId"].as_str().unwrap().to_owned();
        assert_eq!(s.projection(&child).await["thread"]["delegatedFrom"], from);
        assert_eq!(s.work(&child).await.runs, 0);
        threads.push((key, child, low.clone(), high.clone(), false));
    }

    *s.codex.lock().unwrap() = vec![codex_model(MODEL, Some(&["low", "medium"]))];
    *s.claude.lock().unwrap() = vec![claude_model(CLAUDE_MODEL, Some(&["low", "medium"]), false)];
    for (key, thread, low, high, ran) in &threads {
        // The engine's admission hook refuses the effort on every thread. Such a thread keeps
        // the dispatch's own refusal: no idle wording, no `task_refusal`.
        let (code, message, marker) = s
            .refused_call(
                &mut c,
                "conn_thread_configure",
                json!({"threadId": thread, "modelSelection": high}),
            )
            .await;
        assert_eq!(code, "orchestration_error", "{key}: {message}");
        assert!(message.contains("\"high\""), "{key}: {message}");
        assert!(
            !message.contains("keeps its saved selection"),
            "{key}: {message}"
        );
        assert!(marker.is_null(), "{key}: {marker}");
        assert_eq!(s.saved(&mut c, thread).await, *low, "{key}");
        if *ran {
            // The earlier run keeps the selection it ran with.
            let p = s.projection(thread).await;
            assert_eq!(p["runs"].as_array().map_or(0, Vec::len), 1, "{key}");
            assert_eq!(p["runs"][0]["modelSelection"], *low, "{key}");
        }
    }
}

// ---- The neutral `effort` of a model selection, as Orbit's task relay sends it ----------------

/// A selection with the neutral `effort`, and no driver option.
fn neutral(instance: &str, model: &str, effort: Value) -> Value {
    json!({"instanceId": instance, "model": model, "effort": effort})
}

impl Station {
    /// A call the test expects to be refused: its code, message and `task_refusal` marker.
    async fn refused_call(
        &self,
        c: &mut Client<'_>,
        tool: &str,
        args: Value,
    ) -> (String, String, Value) {
        let reply = c
            .request("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        let result = &reply["result"];
        assert_eq!(result["isError"], true, "{reply}");
        let failure: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
            .unwrap_or_else(|_| panic!("{reply}"));
        (
            failure["code"].as_str().unwrap_or_default().to_owned(),
            failure["message"].as_str().unwrap_or_default().to_owned(),
            failure["task_refusal"].clone(),
        )
    }
}

fn launch_args(key: &str, selection: Value) -> Value {
    json!({"projectId": project_id(), "title": key, "clientRequestId": key,
        "modelSelection": selection})
}

/// The instance's driver, not its ID, picks the option: a Codex instance named `codex-research`
/// and a Claude one named `claude-west` take `reasoningEffort` and `effort`. The saved selection
/// holds the option and no `effort`; no selection with an effort gets a default.
#[tokio::test(flavor = "current_thread")]
async fn neutral_effort_launch_maps_to_the_driver_option() {
    let s = station(
        "neutral-effort-launch",
        vec![codex_model(MODEL, Some(&["low", "medium", "high"]))],
        vec![claude_model(CLAUDE_MODEL, Some(&["low", "high"]), false)],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;

    let launched = c
        .ok(
            "conn_thread_launch",
            launch_args("neutral-codex", neutral(CODEX, MODEL, json!("high"))),
        )
        .await;
    let want = json!({"instanceId": CODEX, "model": MODEL,
        "options": [{"id": "reasoningEffort", "value": "high"}]});
    assert_eq!(launched["modelSelection"], want);
    let thread = launched["threadId"].as_str().unwrap();
    assert_eq!(s.saved(&mut c, thread).await, want);

    let launched = c
        .ok(
            "conn_thread_launch",
            launch_args(
                "neutral-claude",
                neutral(CLAUDE, CLAUDE_MODEL, json!("low")),
            ),
        )
        .await;
    assert_eq!(
        launched["modelSelection"],
        json!({"instanceId": CLAUDE, "model": CLAUDE_MODEL,
            "options": [{"id": "effort", "value": "low"}]})
    );

    // Without an effort the selection is saved as given: no option, no default.
    let launched = c
        .ok(
            "conn_thread_launch",
            launch_args("neutral-none", json!({"instanceId": CODEX, "model": MODEL})),
        )
        .await;
    assert_eq!(
        launched["modelSelection"],
        json!({"instanceId": CODEX, "model": MODEL})
    );
}

/// A refused effort or model leaves no thread, carries the typed `task_refusal`, and falls back
/// to nothing: tiered IDs, case and a model with no effort choices are all compared as given.
#[tokio::test(flavor = "current_thread")]
async fn neutral_effort_launch_refuses_what_the_listing_does_not_offer() {
    let s = station(
        "neutral-effort-refused",
        vec![
            codex_model(MODEL, Some(&["low", "medium"])),
            codex_model("gpt-plain", None),
        ],
        vec![claude_model("claude-custom-9[1m]", Some(&["low"]), false)],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let cases = [
        // An effort the model does not list, as typed and in another case.
        (neutral(CODEX, MODEL, json!("high")), "effort_refused"),
        (neutral(CODEX, MODEL, json!("Low")), "effort_refused"),
        (neutral(CODEX, MODEL, json!("")), "effort_refused"),
        (neutral(CODEX, MODEL, json!(7)), "effort_refused"),
        // A model with no effort choices takes no effort.
        (neutral(CODEX, "gpt-plain", json!("low")), "effort_refused"),
        // A model not listed under its exact slug, or on that instance.
        (
            neutral(CODEX, "gpt-custom-8", json!("low")),
            "model_refused",
        ),
        (
            neutral(CLAUDE, "claude-custom-9", json!("low")),
            "model_refused",
        ),
        (
            neutral(CODEX, "claude-custom-9[1m]", json!("low")),
            "model_refused",
        ),
        // An instance the Station does not offer.
        (neutral("codex-other", MODEL, json!("low")), "model_refused"),
    ];
    for (n, (selection, code)) in cases.into_iter().enumerate() {
        let key = format!("neutral-refused-{n}");
        let (error, message, marker) = s
            .refused_call(
                &mut c,
                "conn_thread_launch",
                launch_args(&key, selection.clone()),
            )
            .await;
        assert_eq!(error, "invalid_request", "{selection}: {message}");
        assert_eq!(marker["code"], code, "{selection}: {message}");
        // No thread was made under the key.
        let again = s
            .refused_call(&mut c, "conn_thread_launch", launch_args(&key, selection))
            .await;
        assert_eq!(again.2["code"], code);
    }
    // The tiered ID is listed under that slug, so it works as given.
    c.ok(
        "conn_thread_launch",
        launch_args(
            "neutral-tiered",
            neutral(CLAUDE, "claude-custom-9[1m]", json!("low")),
        ),
    )
    .await;
    // The selection with both forms of one option is an invalid request, not a task refusal.
    let both = json!({"instanceId": CODEX, "model": MODEL, "effort": "low",
        "options": {"reasoningEffort": "medium"}});
    let (code, message, marker) = s
        .refused_call(
            &mut c,
            "conn_thread_launch",
            launch_args("neutral-both", both),
        )
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(marker.is_null(), "{marker}");
    // Another option beside the effort is kept.
    let beside = json!({"instanceId": CODEX, "model": MODEL, "effort": "low",
        "options": {"fastMode": true}});
    let launched = c
        .ok("conn_thread_launch", launch_args("neutral-beside", beside))
        .await;
    assert_eq!(
        launched["modelSelection"]["options"],
        json!([{"id": "fastMode", "value": true}, {"id": "reasoningEffort", "value": "low"}])
    );
}

/// A retry of an accepted launch replays it, though the listing changed since.
#[tokio::test(flavor = "current_thread")]
async fn neutral_effort_launch_retry_replays_after_the_listing_changed() {
    let s = station(
        "neutral-effort-replay",
        vec![codex_model(MODEL, Some(&["low", "high"]))],
        vec![],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let args = launch_args("neutral-replay", neutral(CODEX, MODEL, json!("high")));
    let first = c.ok("conn_thread_launch", args.clone()).await;
    *s.codex.lock().unwrap() = vec![codex_model(MODEL, Some(&["low"]))];
    let again = c.ok("conn_thread_launch", args).await;
    assert_eq!(first["threadId"], again["threadId"]);
    assert_eq!(first["modelSelection"], again["modelSelection"]);
}

/// `conn_thread_configure` maps the same way, and a refusal changes nothing.
#[tokio::test(flavor = "current_thread")]
async fn neutral_effort_configure_maps_and_refuses_before_it_changes_the_thread() {
    let s = station(
        "neutral-effort-configure",
        vec![codex_model(MODEL, Some(&["low", "medium", "high"]))],
        vec![claude_model(CLAUDE_MODEL, Some(&["low", "high"]), false)],
    );
    let mut c = Client::open(&s.f.service, client(true)).await;
    let low = codex(MODEL, effort("low"));
    let thread = idle_launch(&mut c, "neutral-configure", low.clone()).await;

    let (code, _, marker) = s
        .refused_call(
            &mut c,
            "conn_thread_configure",
            json!({"threadId": thread, "modelSelection": neutral(CODEX, MODEL, json!("ultra"))}),
        )
        .await;
    assert_eq!(code, "invalid_request");
    assert_eq!(marker["code"], "effort_refused");
    let (_, _, marker) = s
        .refused_call(
            &mut c,
            "conn_thread_configure",
            json!({"threadId": thread, "modelSelection": neutral(CODEX, "gpt-9", json!("low"))}),
        )
        .await;
    assert_eq!(marker["code"], "model_refused");
    assert_eq!(s.saved(&mut c, &thread).await, low);

    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread, "modelSelection": neutral(CODEX, MODEL, json!("medium"))}),
    )
    .await;
    assert_eq!(
        s.saved(&mut c, &thread).await,
        codex(MODEL, effort("medium"))
    );

    // Switching to the Claude instance takes that driver's option.
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread,
            "modelSelection": neutral(CLAUDE, CLAUDE_MODEL, json!("high"))}),
    )
    .await;
    assert_eq!(
        s.saved(&mut c, &thread).await,
        claude(CLAUDE_MODEL, claude_effort("high"))
    );
}
