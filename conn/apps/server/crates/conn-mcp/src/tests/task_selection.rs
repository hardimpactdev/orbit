//! A task's model selection, as Orbit's task relay sends it to `conn_thread_launch` and
//! `conn_thread_configure`: `exact: true` and a neutral `effort`. The Conn Server checks the instance
//! and the model against its listing whether or not an effort comes, and maps the effort to the
//! exact descriptor the model advertises.

use super::*;

/// A custom Codex instance; its ID is no driver name.
const CODEX: &str = "codex-research";
/// A custom Claude instance.
const CLAUDE: &str = "claude-west";
/// An Antigravity instance: its reasoning select is `thought_level`.
const AGY: &str = "agy-west";
const CODEX_MODEL: &str = "gpt-custom-7";
const CLAUDE_MODEL: &str = "claude-opus-5-5[1m]";
/// A tiered ID: the level is part of the slug.
const TIERED: &str = "gemini-3-pro-high";
const PLAIN: &str = "gemini-plain";

fn choices(ids: &[&str]) -> Vec<Value> {
    ids.iter()
        .map(|id| json!({"id": id, "label": id}))
        .collect()
}

fn model(slug: &str, descriptors: Vec<Value>) -> Value {
    json!({"slug": slug, "name": slug, "isCustom": true,
        "capabilities": {"optionDescriptors": descriptors}})
}

fn select(id: &str, ids: &[&str]) -> Value {
    json!({"id": id, "label": id, "type": "select", "options": choices(ids)})
}

/// A select that sets the reasoning role, as Antigravity's listing does.
fn reasoning(id: &str, ids: &[&str]) -> Value {
    let mut descriptor = select(id, ids);
    descriptor["role"] = json!("reasoning");
    descriptor
}

struct ConnServer {
    f: Fixture,
    agy: Arc<std::sync::Mutex<Vec<Value>>>,
}

fn conn_server(name: &str) -> ConnServer {
    let codex = vec![
        model(
            CODEX_MODEL,
            vec![select("reasoningEffort", &["low", "high"])],
        ),
        model("gpt-plain", vec![]),
    ];
    let claude = vec![model(
        CLAUDE_MODEL,
        vec![select("effort", &["low", "medium", "high"])],
    )];
    let agy = Arc::new(std::sync::Mutex::new(vec![
        model(TIERED, vec![reasoning("thought_level", &["low", "high"])]),
        model(PLAIN, vec![]),
        // The same select ID as Claude's, with no role: Antigravity names no such descriptor.
        model("gemini-effort", vec![select("effort", &["low"])]),
        // Two reasoning selects: no one is the effort.
        model(
            "gemini-two",
            vec![
                reasoning("thought_level", &["low"]),
                reasoning("depth", &["low"]),
            ],
        ),
    ]));
    let listed_agy = agy.clone();
    let f = fixture_listing(
        name,
        None,
        vec![
            Arc::new(FakeProvider::new(CODEX).with_driver("codex")),
            Arc::new(FakeProvider::new(CLAUDE)),
            Arc::new(FakeProvider::new(AGY).with_driver("antigravity")),
        ],
        Arc::new(move || {
            vec![
                listing(CODEX, "codex", "authenticated", json!(codex.clone())),
                listing(
                    CLAUDE,
                    "claudeAgent",
                    "authenticated",
                    json!(claude.clone()),
                ),
                {
                    let mut agy = listing(
                        AGY,
                        "antigravity",
                        "authenticated",
                        json!(listed_agy.lock().unwrap().clone()),
                    );
                    agy["modelFamilies"] = json!(["neon"]);
                    agy
                },
            ]
        }),
        None,
        None,
    );
    ConnServer { f, agy }
}

impl ConnServer {
    /// A call the test expects to be refused: its code, message and `task_refusal` marker.
    async fn refused(&self, c: &mut Client<'_>, tool: &str, args: Value) -> (String, Value) {
        let reply = c
            .request("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        let result = &reply["result"];
        assert_eq!(result["isError"], true, "{args}: {reply}");
        let failure: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
            .unwrap_or_else(|_| panic!("{reply}"));
        (
            failure["code"].as_str().unwrap_or_default().to_owned(),
            failure["task_refusal"].clone(),
        )
    }

    async fn saved(&self, c: &mut Client<'_>, thread: &str) -> Value {
        c.ok("conn_thread_configure", json!({"threadId": thread}))
            .await["modelSelection"]
            .clone()
    }
}

fn task(instance: &str, model: &str, effort: Option<&str>) -> Value {
    let mut selection = json!({"instanceId": instance, "model": model, "exact": true});
    if let Some(effort) = effort {
        selection["effort"] = json!(effort);
    }
    selection
}

fn launch(key: &str, selection: Value) -> Value {
    json!({"projectId": project_id(), "title": key, "clientRequestId": key,
        "modelSelection": selection})
}

/// A thread without a message, as Orbit opens a Task's thread before its prompt.
async fn idle_launch(c: &mut Client<'_>, key: &str, selection: Value) -> String {
    let launched = c.ok("conn_thread_launch", launch(key, selection)).await;
    launched["threadId"].as_str().unwrap().to_owned()
}

/// What a saved selection holds: the effort as the model's own option, and neither key of the
/// task request.
fn saved_option(instance: &str, model: &str, option: &str, value: &str) -> Value {
    json!({"instanceId": instance, "model": model,
        "options": [{"id": option, "value": value}]})
}

/// The `(instance, model, effort, descriptor)` of each driver, the custom instance IDs and a
/// tiered model ID included.
fn accepted() -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
    vec![
        // A custom instance ID whose driver is codex.
        (CODEX, CODEX_MODEL, "high", "reasoningEffort"),
        (CLAUDE, CLAUDE_MODEL, "medium", "effort"),
        // Antigravity: `thought_level`, on a tiered model ID kept as given.
        (AGY, TIERED, "low", "thought_level"),
    ]
}

#[tokio::test(flavor = "current_thread")]
async fn task_selection_launch_follows_the_advertised_descriptor() {
    let s = conn_server("task-selection-launch");
    let mut c = Client::open(&s.f.service, client(true)).await;
    for (n, (instance, model, effort, option)) in accepted().into_iter().enumerate() {
        let launched = c
            .ok(
                "conn_thread_launch",
                launch(&format!("task-ok-{n}"), task(instance, model, Some(effort))),
            )
            .await;
        let want = saved_option(instance, model, option, effort);
        assert_eq!(launched["modelSelection"], want, "{instance}");
        let thread = launched["threadId"].as_str().unwrap();
        assert_eq!(s.saved(&mut c, thread).await, want, "{instance}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn task_selection_without_effort_checks_the_listing_and_sends_no_option() {
    let s = conn_server("task-selection-no-effort");
    let mut c = Client::open(&s.f.service, client(true)).await;
    // A listed model with no effort: saved as given, no option, no marker left.
    for (n, (instance, model)) in [(CODEX, CODEX_MODEL), (CLAUDE, CLAUDE_MODEL), (AGY, TIERED)]
        .into_iter()
        .enumerate()
    {
        let launched = c
            .ok(
                "conn_thread_launch",
                launch(&format!("task-none-{n}"), task(instance, model, None)),
            )
            .await;
        assert_eq!(
            launched["modelSelection"],
            json!({"instanceId": instance, "model": model}),
            "{instance}"
        );
    }
    // A model with no effort descriptor is listed, so it runs without one.
    c.ok(
        "conn_thread_launch",
        launch("task-none-plain", task(AGY, PLAIN, None)),
    )
    .await;

    // An unlisted model, a model under another instance's slug, a tiered slug that is not
    // listed, and an instance the Conn Server does not offer: all refused with no effort asked for.
    let cases = [
        task(CODEX, "gpt-unlisted", None),
        task(CODEX, CLAUDE_MODEL, None),
        task(CLAUDE, "claude-opus-5-5", None),
        task(AGY, "gemini-3-pro", None),
        task("codex-other", CODEX_MODEL, None),
    ];
    for (n, selection) in cases.into_iter().enumerate() {
        let key = format!("task-unlisted-{n}");
        let (code, marker) = s
            .refused(
                &mut c,
                "conn_thread_launch",
                launch(&key, selection.clone()),
            )
            .await;
        assert_eq!(code, "invalid_request", "{selection}");
        assert_eq!(marker["code"], "model_refused", "{selection}");
        // A refused launch left no thread under its key.
        let (_, again) = s
            .refused(&mut c, "conn_thread_launch", launch(&key, selection))
            .await;
        assert_eq!(again["code"], "model_refused");
    }
}

/// An instance the settings disable is not offered to a task.
#[tokio::test(flavor = "current_thread")]
async fn task_selection_refuses_a_disabled_instance() {
    let disabled: Arc<std::sync::Mutex<bool>> = Arc::default();
    let flag = disabled.clone();
    let f = fixture_listing(
        "task-selection-disabled",
        None,
        vec![Arc::new(FakeProvider::new(CODEX).with_driver("codex"))],
        Arc::new(move || {
            let mut entry = listing(
                CODEX,
                "codex",
                "authenticated",
                json!([model(
                    CODEX_MODEL,
                    vec![select("reasoningEffort", &["low"])]
                )]),
            );
            if *flag.lock().unwrap() {
                entry["enabled"] = json!(false);
            }
            vec![entry]
        }),
        None,
        None,
    );
    let s = ConnServer {
        f,
        agy: Arc::default(),
    };
    let mut c = Client::open(&s.f.service, client(true)).await;
    c.ok(
        "conn_thread_launch",
        launch("task-enabled", task(CODEX, CODEX_MODEL, None)),
    )
    .await;
    *disabled.lock().unwrap() = true;
    for (n, effort) in [None, Some("low")].into_iter().enumerate() {
        let (code, marker) = s
            .refused(
                &mut c,
                "conn_thread_launch",
                launch(
                    &format!("task-disabled-{n}"),
                    task(CODEX, CODEX_MODEL, effort),
                ),
            )
            .await;
        assert_eq!(code, "invalid_request");
        assert_eq!(marker["code"], "model_refused");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn task_selection_refuses_an_effort_the_model_does_not_advertise() {
    let s = conn_server("task-selection-effort-refused");
    let mut c = Client::open(&s.f.service, client(true)).await;
    let cases = [
        // A choice the descriptor does not list: exact text, no case folding, no alias.
        task(AGY, TIERED, Some("medium")),
        task(AGY, TIERED, Some("High")),
        task(CODEX, CODEX_MODEL, Some("medium")),
        task(CLAUDE, CLAUDE_MODEL, Some("xhigh")),
        task(CLAUDE, CLAUDE_MODEL, Some("")),
        // A listed model with no effort descriptor takes no effort.
        task(AGY, PLAIN, Some("low")),
        task(CODEX, "gpt-plain", Some("low")),
        // A driver whose model sets no reasoning role and is not one named: no `effort` guess.
        task(AGY, "gemini-effort", Some("low")),
        // Two reasoning selects are ambiguous.
        task(AGY, "gemini-two", Some("low")),
    ];
    for (n, selection) in cases.into_iter().enumerate() {
        let (code, marker) = s
            .refused(
                &mut c,
                "conn_thread_launch",
                launch(&format!("task-effort-{n}"), selection.clone()),
            )
            .await;
        assert_eq!(code, "invalid_request", "{selection}");
        assert_eq!(marker["code"], "effort_refused", "{selection}");
    }
    // An effort asked for the same option twice is an invalid request, not a task refusal.
    let mut both = task(AGY, TIERED, Some("low"));
    both["options"] = json!({"thought_level": "high"});
    let (code, marker) = s
        .refused(&mut c, "conn_thread_launch", launch("task-both", both))
        .await;
    assert_eq!(code, "invalid_request");
    assert!(marker.is_null(), "{marker}");
}

/// The listing is read live: a descriptor that changes changes the answer.
#[tokio::test(flavor = "current_thread")]
async fn task_selection_reads_the_current_listing() {
    let s = conn_server("task-selection-live");
    let mut c = Client::open(&s.f.service, client(true)).await;
    *s.agy.lock().unwrap() = vec![model(TIERED, vec![reasoning("thought_level", &["high"])])];
    let (_, marker) = s
        .refused(
            &mut c,
            "conn_thread_launch",
            launch("task-live", task(AGY, TIERED, Some("low"))),
        )
        .await;
    assert_eq!(marker["code"], "effort_refused");
    *s.agy.lock().unwrap() = vec![model(TIERED, vec![reasoning("level", &["low"])])];
    let launched = c
        .ok(
            "conn_thread_launch",
            launch("task-live", task(AGY, TIERED, Some("low"))),
        )
        .await;
    assert_eq!(
        launched["modelSelection"],
        saved_option(AGY, TIERED, "level", "low")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn task_selection_configure_follows_the_advertised_descriptor() {
    let s = conn_server("task-selection-configure");
    let mut c = Client::open(&s.f.service, client(true)).await;
    let start = json!({"instanceId": CODEX, "model": "gpt-plain"});
    let thread = idle_launch(&mut c, "task-configure", start.clone()).await;

    for (instance, model, effort, option) in accepted() {
        c.ok(
            "conn_thread_configure",
            json!({"threadId": thread, "modelSelection": task(instance, model, Some(effort))}),
        )
        .await;
        assert_eq!(
            s.saved(&mut c, &thread).await,
            saved_option(instance, model, option, effort),
            "{instance}"
        );
    }
    // Without an effort the model's default stays and no option is saved.
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread, "modelSelection": task(AGY, TIERED, None)}),
    )
    .await;
    assert_eq!(
        s.saved(&mut c, &thread).await,
        json!({"instanceId": AGY, "model": TIERED})
    );

    // Each refusal leaves the saved selection as it was.
    let kept = s.saved(&mut c, &thread).await;
    let cases = [
        (task(AGY, "gemini-3-pro", None), "model_refused"),
        (task(CODEX, "gpt-unlisted", Some("low")), "model_refused"),
        (task("codex-other", CODEX_MODEL, None), "model_refused"),
        (task(AGY, TIERED, Some("medium")), "effort_refused"),
        (task(AGY, PLAIN, Some("low")), "effort_refused"),
        (task(AGY, "gemini-effort", Some("low")), "effort_refused"),
    ];
    for (selection, code) in cases {
        let (error, marker) = s
            .refused(
                &mut c,
                "conn_thread_configure",
                json!({"threadId": thread, "modelSelection": selection}),
            )
            .await;
        assert_eq!(error, "invalid_request", "{selection}");
        assert_eq!(marker["code"], code, "{selection}");
        assert_eq!(s.saved(&mut c, &thread).await, kept, "{selection}");
    }
}

/// A caller that sends neither `exact` nor `effort` is refused a model the instance does not
/// list too, on a launch and on a configure, and nothing is saved.
#[tokio::test(flavor = "current_thread")]
async fn ordinary_callers_are_refused_an_unlisted_model() {
    let s = conn_server("task-selection-ordinary");
    let mut c = Client::open(&s.f.service, client(true)).await;
    for (instance, listed) in [(CODEX, "gpt-plain"), (CLAUDE, CLAUDE_MODEL)] {
        for (n, selection) in [
            json!({"instanceId": instance, "model": "on-no-list"}),
            // `exact: false` is an ordinary caller too.
            json!({"instanceId": instance, "model": "on-no-list", "exact": false}),
        ]
        .into_iter()
        .enumerate()
        {
            let key = format!("ordinary-{instance}-{n}");
            let (code, marker) = s
                .refused(&mut c, "conn_thread_launch", launch(&key, selection))
                .await;
            assert_eq!(code, "invalid_request", "{key}");
            assert_eq!(marker["code"], "model_refused", "{key}: {marker}");
        }
        let own = json!({"instanceId": instance, "model": listed});
        let thread = idle_launch(&mut c, &format!("ordinary-{instance}"), own.clone()).await;
        let (code, _) = s
            .refused(
                &mut c,
                "conn_thread_configure",
                json!({"threadId": thread,
                    "modelSelection": {"instanceId": instance, "model": "on-no-list"}}),
            )
            .await;
        assert_eq!(code, "orchestration_error", "{instance}");
        assert_eq!(s.saved(&mut c, &thread).await, own);
    }
    // `exact: false` never reaches the thread.
    let launched = c
        .ok(
            "conn_thread_launch",
            launch(
                "ordinary-listed",
                json!({"instanceId": CODEX, "model": CODEX_MODEL, "exact": false}),
            ),
        )
        .await;
    assert_eq!(
        launched["modelSelection"],
        json!({"instanceId": CODEX, "model": CODEX_MODEL})
    );
    // A marker that is not a boolean is an invalid request, not a task refusal.
    let (code, marker) = s
        .refused(
            &mut c,
            "conn_thread_launch",
            launch(
                "ordinary-bad",
                json!({"instanceId": CODEX, "model": CODEX_MODEL, "exact": "yes"}),
            ),
        )
        .await;
    assert_eq!(code, "invalid_request");
    assert!(marker.is_null(), "{marker}");
}

/// A retry of an accepted task launch replays it, though the listing changed since.
#[tokio::test(flavor = "current_thread")]
async fn task_selection_retry_replays_after_the_listing_changed() {
    let s = conn_server("task-selection-replay");
    let mut c = Client::open(&s.f.service, client(true)).await;
    let args = launch("task-replay", task(AGY, TIERED, None));
    let first = c.ok("conn_thread_launch", args.clone()).await;
    *s.agy.lock().unwrap() = vec![];
    let again = c.ok("conn_thread_launch", args).await;
    assert_eq!(first["threadId"], again["threadId"]);
    assert_eq!(first["modelSelection"], again["modelSelection"]);
}

#[tokio::test(flavor = "current_thread")]
async fn model_family_remote_and_local_launch_pin_before_task_effort_and_replay() {
    let s = conn_server("family-destination");
    let mut c = Client::open(&s.f.service, client(true)).await;
    let entry = |id: &str| {
        let mut row = model(id, vec![reasoning("thought_level", &["low", "high"])]);
        row["capabilities"]["family"] = json!({"key":"neon","label":"Neon","version":"4"});
        row["isCustom"] = json!(false);
        row
    };
    *s.agy.lock().unwrap() = vec![entry("gemini-4-neon")];
    let request = task(AGY, "neon", Some("high"));
    let id = idle_launch(&mut c, "family-task", request.clone()).await;
    let expected = saved_option(AGY, "gemini-4-neon", "thought_level", "high");
    assert_eq!(s.saved(&mut c, &id).await, expected);
    *s.agy.lock().unwrap() = vec![entry("gemini-5-neon")];
    let mut prompt = launch("family-task", request.clone());
    prompt["message"] = json!("first");
    // A CLI which dropped the saved release must refuse the first prompt,
    // even though it advertises a newer member of the requested family.
    let (_, marker) = s
        .refused(&mut c, "conn_thread_launch", prompt.clone())
        .await;
    assert_eq!(marker["code"], "model_refused");
    assert_eq!(s.saved(&mut c, &id).await, expected);
    let mut previous = entry("gemini-4-neon");
    previous["isLegacy"] = json!(true);
    *s.agy.lock().unwrap() = vec![previous, entry("gemini-5-neon")];
    let started = c.ok("conn_thread_launch", prompt).await;
    assert_eq!(started["modelSelection"], expected);
    assert_eq!(
        projection_of(&s.f, &id).await["runs"][0]["modelSelection"],
        expected
    );
    let mut remote = launch("family-there", json!({"instanceId":AGY,"model":"neon"}));
    remote["message"] = json!("remote");
    remote["delegatedFrom"] =
        json!({"environmentId":"elsewhere","threadId":"parent","title":"Parent"});
    let launched = c
        .ok(crate::remote_tasks::DELEGATE_LAUNCH, remote.clone())
        .await;
    assert_eq!(launched["modelSelection"]["model"], "gemini-5-neon");
    let remote_id = launched["threadId"].as_str().unwrap();
    assert_eq!(
        projection_of(&s.f, remote_id).await["runs"][0]["modelSelection"],
        launched["modelSelection"]
    );
    *s.agy.lock().unwrap() = vec![entry("gemini-5-neon")];
    let (_, marker) = s
        .refused(
            &mut c,
            "conn_thread_launch",
            launch("missing", task(AGY, "gemini-4-neon", None)),
        )
        .await;
    assert_eq!(marker["code"], "model_refused");
    *s.agy.lock().unwrap() = vec![];
    let replay = c.ok(crate::remote_tasks::DELEGATE_LAUNCH, remote).await;
    assert_eq!(replay["modelSelection"], launched["modelSelection"]);
    let again = idle_launch(&mut c, "family-task", request).await;
    assert_eq!(again, id);
    assert_eq!(s.saved(&mut c, &id).await, expected);
}

#[tokio::test]
async fn model_family_capabilities_search_and_delegate_keep_legacy_parent() {
    let live = conn_provider::LiveManifest::default();
    let family = |key: &str, id: &str| {
        json!({"provider": "claude", "family": key, "label": key, "latest": id,
            "effective": id, "pin": null})
    };
    let release = |key: &str, id: &str, version: &str, legacy: bool| {
        json!({"provider": "claude", "id": id, "family": key, "version": version,
            "legacy": legacy})
    };
    let policy = serde_json::from_value(json!({"schema_version": 1, "revision": 15,
        "families": [family("haiku", "claude-haiku-5-5"), family("opus", "claude-opus-5-6")],
        "models": [release("haiku", "claude-haiku-5-5", "5.5", false),
            release("opus", "claude-opus-5-6", "5.6", false),
            release("opus", "claude-opus-5-5", "5.5", true),
            release("opus", "claude-opus-5", "5", true)]}))
    .unwrap();
    assert!(conn_provider::manifest::valid_catalog(&policy));
    live.replace(policy);
    let listing_live = live.clone();
    let f = fixture_listing(
        "family-delegate",
        None,
        vec![Arc::new(FakeProvider::new("claudeAgent"))],
        Arc::new(move || {
            let descriptors = vec![select("effort", &["low", "high"])];
            let rows: Vec<_> = ["claude-haiku-5-5","claude-opus-5-5","claude-opus-5","other"].into_iter()
                .map(|slug|json!({"slug":slug,"name":slug,"isCustom":false,"capabilities":{"optionDescriptors":descriptors}})).collect();
            vec![listing_live.classify(listing(
                "claudeAgent",
                "claudeAgent",
                "authenticated",
                json!(rows),
            ))]
        }),
        None,
        None,
    );
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let caps = agent.ok("orchestrator_capabilities", json!({})).await;
    let models = caps["providers"][0]["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    let best = models
        .iter()
        .find(|m| m["family"]["key"] == "opus")
        .unwrap();
    assert_eq!(best["id"], "claude-opus-5-5");
    assert_eq!(best["hint"], "5.6 available — update CLI");
    let search = agent
        .ok("orchestrator_capabilities", json!({"search":"other"}))
        .await;
    assert_eq!(search["providers"][0]["models"][0]["id"], "other");
    let args = json!({"task":"hang","target":{"model":"opus","options":{"effort":"high"}},"clientRequestId":"one"});
    let child = agent.ok("delegate_task", args.clone()).await;
    let child_id = child["childThreadId"].as_str().unwrap();
    until_provider_turn(&f, child_id).await;
    let expected = saved_option("claudeAgent", "claude-opus-5-5", "effort", "high");
    assert_eq!(thread_field(&f, child_id, "modelSelection").await, expected);
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../../contracts/ai-router-models.json"
    ))
    .unwrap();
    live.replace(serde_json::from_value(fixture["pin"]["answer"]["catalog"].clone()).unwrap());
    let caps = agent.ok("orchestrator_capabilities", json!({})).await;
    assert_eq!(caps["inheritedModel"], "claude-haiku-5-5");
    assert_eq!(caps["providers"][0]["models"], json!([]));
    let replay = agent.ok("delegate_task", args).await;
    assert_eq!(replay["childThreadId"], child_id);
    assert_eq!(thread_field(&f, child_id, "modelSelection").await, expected);
    let explicit = agent
        .ok(
            "delegate_task",
            json!({"task":"usage","mode":"wait","target":{"model":"claude-opus-5"}}),
        )
        .await;
    assert_eq!(explicit["model"], "claude-opus-5");
    assert_eq!(explicit["executedModel"], "fake-model");
    operator
        .ok("conn_thread_interrupt", json!({"threadId":parent}))
        .await;
    f.service.config.engine.shutdown().await;
}

#[tokio::test]
async fn model_family_active_detail_distinguishes_queued_selection_and_provider_report() {
    let s = conn_server("family-detail");
    let projection = json!({
        "thread":{"id":"t","modelSelection":{"instanceId":CODEX,"model":"future"}},
        "runs":[{"id":"r","status":"running","activeAttemptId":"a","modelSelection":{"instanceId":AGY,"model":"gemini-4-neon"}}],
        "providerTurns":[{"runAttemptId":"a","model":"gemini-4-neon-high"},{"runAttemptId":"old","model":"previous"}]
    });
    let detail = crate::view::thread_detail(
        &s.f.service.config,
        &client(true),
        &projection,
        "",
        crate::view::Page::First,
        None,
    );
    assert_eq!(detail["providerInstanceId"], AGY);
    assert_eq!(detail["model"], "gemini-4-neon");
    assert_eq!(detail["executedModel"], "gemini-4-neon-high");
    assert_eq!(
        crate::view::inherited_selection(&projection)["model"],
        detail["model"]
    );
}

#[tokio::test]
async fn model_family_grok_default_launch_search_and_delegate() {
    let live = hub();
    let f = fixture_listing(
        "family-grok",
        None,
        vec![
            Arc::new(FakeProvider::new("claudeAgent")),
            Arc::new(FakeProvider::new("grok").with_driver("grok")),
        ],
        Arc::new(move || {
            vec![live.classify(listing(
                "grok",
                "grok",
                "authenticated",
                json!([
                    {"slug":"grok-4.6","name":"Grok 4.6","isCustom":false},
                    {"slug":"grok-4.7","name":"Grok 4.7","isCustom":false,"isDefault":true}
                ]),
            ))]
        }),
        None,
        None,
    );
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let caps = agent.ok("orchestrator_capabilities", json!({})).await;
    let models = caps["providers"][0]["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], "grok-4.7");
    let search = agent
        .ok("orchestrator_capabilities", json!({"search":"grok-4.6"}))
        .await;
    assert_eq!(search["providers"][0]["models"][0]["id"], "grok-4.6");
    let launched = operator
        .ok(
            "conn_thread_launch",
            json!({"projectId":project_id(),"title":"Grok default"}),
        )
        .await;
    assert_eq!(
        launched["modelSelection"],
        json!({"instanceId":"grok","model":"grok-4.7"})
    );
    let child = agent
        .ok(
            "delegate_task",
            json!({"task":"hello","mode":"wait","target":{"driverKind":"grok"}}),
        )
        .await;
    assert_eq!(child["model"], "grok-4.7");
    operator
        .ok("conn_thread_interrupt", json!({"threadId":parent}))
        .await;
    f.service.config.engine.shutdown().await;
}

/// A child is a fresh thread: a model it inherits from its parent must still be listed. The
/// parent itself goes on, and a named model the instance lists runs.
#[tokio::test]
async fn a_delegate_does_not_inherit_a_model_that_left_the_list() {
    let models = Arc::new(std::sync::Mutex::new(vec![
        model("claude-haiku-5-5", vec![]),
        model("other", vec![]),
    ]));
    let listed = models.clone();
    let f = fixture_listing(
        "delegate-inherit-gone",
        None,
        vec![Arc::new(FakeProvider::new("claudeAgent"))],
        Arc::new(move || {
            let models = json!(listed.lock().unwrap().clone());
            vec![listing(
                "claudeAgent",
                "claudeAgent",
                "authenticated",
                models,
            )]
        }),
        None,
        None,
    );
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    models.lock().unwrap().remove(0);
    let (code, message) = agent
        .failure("delegate_task", json!({"task": "hello"}))
        .await;
    assert_eq!(code, "model_unavailable", "{message}");
    assert!(message.contains("claude-haiku-5-5"), "{message}");
    assert_eq!(projection_of(&f, &parent).await["subagents"], json!([]));
    let child = agent
        .ok(
            "delegate_task",
            json!({"task": "hello", "mode": "wait", "target": {"model": "other"}}),
        )
        .await;
    assert_eq!(child["model"], "other");
    operator
        .ok("conn_thread_interrupt", json!({"threadId": parent}))
        .await;
    f.service.config.engine.shutdown().await;
}

/// The shared AI Router fixture, as the Hub delivers it.
fn hub() -> conn_provider::LiveManifest {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../../../contracts/ai-router-models.json"
    ))
    .unwrap();
    let live = conn_provider::LiveManifest::default();
    live.replace(serde_json::from_value(fixture["list"]["answer"]["catalog"].clone()).unwrap());
    live
}

/// Every provider runs a Hub model its CLI does not report, by exact ID and at an effort the
/// Hub lists, for a task and for a delegate. A model on neither list, an effort the Hub does
/// not list, and a family with nothing to run are refused.
#[tokio::test]
async fn hub_models_launch_by_exact_id_on_every_provider() {
    const CASES: [(&str, &str, &str, &str, &str); 4] = [
        ("claudeAgent", "claude-opus-5-5", "effort", "max", "opus"),
        (
            "codex",
            "gpt-6.10-astra",
            "reasoningEffort",
            "xhigh",
            "astra",
        ),
        (
            "antigravity",
            "gemini-4-neon",
            "thought_level",
            "high",
            "neon",
        ),
        ("grok", "grok-4.7", "reasoningEffort", "xhigh", "grok"),
    ];
    let live = hub();
    let f = fixture_listing(
        "hub-exact",
        None,
        CASES
            .iter()
            .map(|(driver, ..)| {
                Arc::new(FakeProvider::new(driver).with_driver(driver))
                    as Arc<dyn conn_provider::Provider>
            })
            .collect(),
        Arc::new(move || {
            CASES
                .iter()
                .map(|(driver, ..)| {
                    let cli = json!([{"slug": "cli-only", "name": "CLI only", "isCustom": false},
                        {"slug": "claude-haiku-5-5", "name": "Haiku", "isCustom": false}]);
                    live.classify(listing(driver, driver, "authenticated", cli))
                })
                .collect()
        }),
        None,
        None,
    );
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    for (instance, model, option, effort, family) in CASES {
        let launched = operator
            .ok(
                "conn_thread_launch",
                launch(
                    &format!("{instance}-hub"),
                    task(instance, model, Some(effort)),
                ),
            )
            .await;
        assert_eq!(
            launched["modelSelection"],
            saved_option(instance, model, option, effort)
        );
        operator
            .ok(
                "conn_thread_launch",
                launch(&format!("{instance}-cli"), task(instance, "cli-only", None)),
            )
            .await;
        let child = agent
            .ok(
                "delegate_task",
                json!({"task": "hello", "mode": "wait", "target": {
                    "providerInstanceId": instance, "model": model, "options": {option: effort}}}),
            )
            .await;
        assert_eq!(child["model"], model, "{child}");
        for (name, refused, code) in [
            ("model", task(instance, "on-no-list", None), "model_refused"),
            (
                "effort",
                task(instance, model, Some("turbo")),
                "effort_refused",
            ),
            ("family", task(instance, family, None), "model_refused"),
        ] {
            let args = launch(&format!("{instance}-{name}"), refused);
            let failure = operator
                .request(
                    "tools/call",
                    json!({"name": "conn_thread_launch", "arguments": args}),
                )
                .await;
            let text = failure["result"]["content"][0]["text"].as_str().unwrap();
            let failure: Value = serde_json::from_str(text).unwrap();
            assert_eq!(
                failure["task_refusal"]["code"], code,
                "{instance}: {failure}"
            );
        }
        let (code, message) = agent
            .failure(
                "delegate_task",
                json!({"task": "hello", "target": {
                    "providerInstanceId": instance, "model": "on-no-list"}}),
            )
            .await;
        assert_eq!(code, "model_unavailable", "{message}");
    }
    operator
        .ok("conn_thread_interrupt", json!({"threadId": parent}))
        .await;
    f.service.config.engine.shutdown().await;
}

/// Two Antigravity models name their thinking option differently. A task on each at a level only
/// the Hub lists launches with that model's own option.
#[tokio::test(flavor = "current_thread")]
async fn a_task_uses_the_thinking_option_its_antigravity_model_names() {
    const MODELS: [(&str, &str); 2] = [
        ("gemini-a", "thought_level"),
        ("gemini-b", "thinking_level"),
    ];
    let models: Vec<Value> = MODELS
        .iter()
        .map(|(slug, _)| {
            json!({"provider": "antigravity", "id": slug, "legacy": true,
                "effort_levels": ["low", "xhigh"]})
        })
        .collect();
    let live = conn_provider::LiveManifest::default();
    live.replace(
        serde_json::from_value(json!({"schema_version": 1, "revision": 1, "families": [],
            "models": models}))
        .unwrap(),
    );
    let f = fixture_listing(
        "task-selection-own-thinking",
        None,
        vec![Arc::new(FakeProvider::new(AGY).with_driver("antigravity"))],
        Arc::new(move || {
            let cli = MODELS.map(|(slug, option)| {
                json!({"slug": slug, "name": slug, "isCustom": false,
                    "capabilities": {"optionDescriptors": [reasoning(option, &["low"])]}})
            });
            vec![live.classify(listing(AGY, "antigravity", "authenticated", json!(cli)))]
        }),
        None,
        None,
    );
    let mut c = Client::open(&f.service, client(true)).await;
    for (slug, option) in MODELS {
        let launched = c
            .ok(
                "conn_thread_launch",
                launch(&format!("own-{slug}"), task(AGY, slug, Some("xhigh"))),
            )
            .await;
        assert_eq!(
            launched["modelSelection"],
            saved_option(AGY, slug, option, "xhigh")
        );
    }
}
