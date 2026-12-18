//! A task's model selection, as Orbit's task relay sends it to `conn_thread_launch` and
//! `conn_thread_configure`: `exact: true` and a neutral `effort`. The Station checks the instance
//! and the model against its listing whether or not an effort comes, and maps the effort to the
//! exact descriptor the model advertises. An ordinary caller is not checked.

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

struct Station {
    f: Fixture,
    agy: Arc<std::sync::Mutex<Vec<Value>>>,
}

fn station(name: &str) -> Station {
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
                listing(
                    AGY,
                    "antigravity",
                    "authenticated",
                    json!(listed_agy.lock().unwrap().clone()),
                ),
            ]
        }),
        None,
        None,
    );
    Station { f, agy }
}

impl Station {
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
    let s = station("task-selection-launch");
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
    let s = station("task-selection-no-effort");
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
    // listed, and an instance the Station does not offer: all refused with no effort asked for.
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
    let s = Station {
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
    let s = station("task-selection-effort-refused");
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
    let s = station("task-selection-live");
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
    let s = station("task-selection-configure");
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

/// A caller that sends neither `exact` nor `effort` keeps today's behavior: the Station does
/// not check the listing for it.
#[tokio::test(flavor = "current_thread")]
async fn ordinary_callers_are_not_checked_against_the_listing() {
    let s = station("task-selection-ordinary");
    let mut c = Client::open(&s.f.service, client(true)).await;
    for (n, selection) in [
        // The engine leaves a Codex model it does not list to the provider. (It refuses an
        // unlisted Antigravity model for every caller: `conn-engine`'s ACP admission.)
        json!({"instanceId": CODEX, "model": "gpt-unlisted"}),
        // `exact: false` is an ordinary caller too, and the key never reaches the thread.
        json!({"instanceId": CODEX, "model": "gpt-unlisted-2", "exact": false}),
    ]
    .into_iter()
    .enumerate()
    {
        let launched = c
            .ok(
                "conn_thread_launch",
                launch(&format!("ordinary-{n}"), selection.clone()),
            )
            .await;
        let mut want = selection;
        want.as_object_mut().unwrap().remove("exact");
        assert_eq!(launched["modelSelection"], want);
    }
    let thread = idle_launch(
        &mut c,
        "ordinary-configure",
        json!({"instanceId": CODEX, "model": "gpt-plain"}),
    )
    .await;
    c.ok(
        "conn_thread_configure",
        json!({"threadId": thread,
            "modelSelection": {"instanceId": CODEX, "model": "gpt-unlisted"}}),
    )
    .await;
    assert_eq!(
        s.saved(&mut c, &thread).await,
        json!({"instanceId": CODEX, "model": "gpt-unlisted"})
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
    let s = station("task-selection-replay");
    let mut c = Client::open(&s.f.service, client(true)).await;
    let args = launch("task-replay", task(AGY, TIERED, None));
    let first = c.ok("conn_thread_launch", args.clone()).await;
    *s.agy.lock().unwrap() = vec![];
    let again = c.ok("conn_thread_launch", args).await;
    assert_eq!(first["threadId"], again["threadId"]);
    assert_eq!(first["modelSelection"], again["modelSelection"]);
}
