use super::*;

#[tokio::test]
async fn clearing_a_released_roster_preserves_the_selected_provider() {
    let db = TempDb::new("switch-with-background-roster");
    let (engine, _, _) = open_two(&db);
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "start", "background-task")).await;
    let first = run_to_end(&engine, "t1", "run:t1:1").await;
    let old_thread = &first["thread"]["activeProviderThreadId"];
    assert!(old_thread.is_string());
    assert_eq!(
        first["providerThreads"][0]["pendingBackgroundTasks"][0]["taskId"],
        "bg-1"
    );

    let mut events = engine
        .subscribe_thread(from_json(json!({"threadId":"t1"})).unwrap())
        .await
        .unwrap();
    next(&mut events).await;
    dispatch(&engine, model_selection_set("switch", "codex")).await;
    loop {
        let message = next(&mut events).await;
        let event = &message["event"];
        if event["type"] == "provider-thread.updated"
            && &event["payload"]["id"] == old_thread
            && event["payload"]["pendingBackgroundTasks"] == json!([])
        {
            break;
        }
    }
    let view = projection(&engine, "t1").await;
    assert_eq!(view["thread"]["providerInstanceId"], "codex");
    assert!(view["thread"]["activeProviderThreadId"].is_null());
    assert_eq!(
        view["providerThreads"][0]["pendingBackgroundTasks"],
        json!([])
    );
    // A client resuming at the historical roster also gets the current selection.
    let next_event = next(&mut events).await;
    assert_eq!(next_event["event"]["type"], "thread.metadata-updated");
    assert_eq!(next_event["event"]["payload"], view["thread"]);
    let shell = engine
        .inner()
        .db(|store| store.stored_shell("t1"))
        .await
        .unwrap()
        .unwrap();
    assert!(shell["activeProviderThreadId"].is_null());

    dispatch(&engine, message("t1", "next", "continue")).await;
    let second = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(
        second["runs"][1]["providerThreadId"],
        "provider-thread:codex:t1"
    );
}

#[tokio::test]
async fn idle_release_uses_the_opened_provider_capability_and_the_operator_override() {
    use crate::IdleTimeout::{After, Disabled, ProviderDefault};
    for (case, native, policy, threshold, pinned) in [
        ("native", true, ProviderDefault, 120, false),
        ("legacy", false, ProviderDefault, 1800, false),
        (
            "override",
            true,
            After(Duration::from_secs(300)),
            300,
            false,
        ),
        ("zero", true, Disabled, 86_400, false),
        ("pinned", true, ProviderDefault, 120, true),
    ] {
        let db = TempDb::new(&format!("provider-idle-{case}"));
        let clock = Arc::new(crate::ManualClock::at(1_800_000_000_000));
        let mut provider =
            FakeProvider::new("claudeAgent").with_background_tasks_end_with_process(false);
        if native {
            provider = provider.with_native_resume();
        }
        let provider = Arc::new(provider);
        let mut config = EngineConfig::new(db.path());
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.clock = clock.clone();
        config.providers = vec![provider.clone()];
        config.idle_session = policy;
        config.idle_max_hold = Duration::from_secs(600);
        let engine = SqliteEngine::open(config).unwrap();
        dispatch(&engine, create("t1", "create")).await;
        dispatch(
            &engine,
            message(
                "t1",
                "first",
                if pinned { "background-hold" } else { "first" },
            ),
        )
        .await;
        let projection = run_to_end(&engine, "t1", "run:t1:1").await;
        let native_thread = projection["providerThreads"][0]["nativeThreadRef"]["nativeId"].clone();
        assert!(native_thread.is_string());
        clock.advance(Duration::from_secs(threshold - 1));
        engine.release_idle_sessions().await;
        assert_eq!(engine.inner().live_count(), 1, "{case} before deadline");
        clock.advance(Duration::from_secs(1));
        engine.release_idle_sessions().await;
        if pinned {
            assert_eq!(engine.inner().live_count(), 1, "pinned at deadline");
            clock.advance(Duration::from_secs(600));
            engine.release_idle_sessions().await;
        }
        if policy == Disabled {
            assert_eq!(engine.inner().live_count(), 1, "zero disables idle cleanup");
        } else {
            assert_eq!(engine.inner().live_count(), 0, "{case}");
            dispatch(&engine, message("t1", "second", "second")).await;
            let projection = run_to_end(&engine, "t1", "run:t1:2").await;
            assert_eq!(projection["runs"][1]["status"], "completed");
            assert_eq!(
                projection["providerThreads"][0]["nativeThreadRef"]["nativeId"],
                native_thread
            );
            assert_eq!(
                provider.sessions.load(std::sync::atomic::Ordering::SeqCst),
                2
            );
            let resumed = crate::lock(&provider.resumes).clone();
            assert!(
                resumed.iter().any(|s| s
                    .split_once(' ')
                    .is_some_and(|(id, _)| Some(id) == native_thread.as_str())),
                "{resumed:?}"
            );
        }
    }
}

#[tokio::test]
async fn steer_forwards_the_message_selection_and_explicit_rename_reaches_the_live_session() {
    let db = TempDb::new("provider-steer-model-title");
    let fake = FakeProvider::new("codex").with_driver("codex");
    let controls = fake.native_controls.clone();
    let (engine, mut thread) = hanging_turn(&db, vec![fake], "codex").await;
    dispatch(
        &engine,
        json!({"type":"thread.metadata.update","commandId":"rename",
        "threadId":"t1","title":"Native name"}),
    )
    .await;
    let selection = json!({"instanceId":"codex","model":"m",
        "options":[{"id":"serviceTier","value":"fast"}]});
    let mut steer = message_with(
        "t1",
        "steer",
        "steer with fast",
        json!({"type":"steer_active","targetRunId":"run:t1:1"}),
        None,
    );
    steer["modelSelection"] = selection.clone();
    dispatch(&engine, steer).await;
    assert_eq!(until_run_status(&mut thread, "run:t1:1").await, "completed");
    assert_eq!(
        *crate::lock(&controls),
        [json!({"rename":"Native name"}), json!({"steer":selection})]
    );
}

#[tokio::test]
async fn grok_reopens_on_mode_changes_and_protects_existing_background_work() {
    let db = TempDb::new("provider-grok-warm-policy");
    let (engine, grok) = open_with(&db, FakeProvider::new("privateGrok").with_driver("grok"));
    let mut create = create("t1", "create");
    create["modelSelection"] = json!({"instanceId":"privateGrok","model":"grok-build"});
    dispatch(&engine, create).await;
    for (i, (mode, prompt, status)) in [
        ("full-access", "first", "completed"),
        ("approval-required", "second", "completed"),
        ("approval-required", "third", "completed"),
        ("full-access", "background-reported", "completed"),
        ("approval-required", "do not start", "failed"),
    ]
    .into_iter()
    .enumerate()
    {
        dispatch(
            &engine,
            json!({"type":"thread.runtime-mode.set","commandId":format!("mode{i}"),
            "threadId":"t1","runtimeMode":mode}),
        )
        .await;
        dispatch(&engine, message("t1", &format!("message{i}"), prompt)).await;
        let projection = run_to_end(&engine, "t1", &format!("run:t1:{}", i + 1)).await;
        assert_eq!(projection["runs"][i]["status"], status);
    }
    let modes: Vec<_> = crate::lock(&grok.opened_policies)
        .iter()
        .map(|p| p["runtimeMode"].clone())
        .collect();
    assert_eq!(modes, ["full-access", "approval-required", "full-access"]);
    assert!(
        engine
            .inner()
            .live_thread("t1")
            .unwrap()
            .has_background_work()
    );
    assert!(
        !crate::lock(&grok.calls)
            .iter()
            .any(|c| c == "start run:t1:5")
    );
    dispatch(
        &engine,
        json!({"type":"thread.stop","commandId":"stop","threadId":"t1"}),
    )
    .await;
    timeout(Duration::from_secs(3), async {
        while engine
            .inner()
            .live_thread("t1")
            .is_some_and(|live| live.has_background_work())
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "Stop did not release the earlier native background task: {:?}",
            crate::lock(&grok.calls)
        )
    });
    dispatch(
        &engine,
        message("t1", "after-stop", "continue under approvals"),
    )
    .await;
    let projection = run_to_end(&engine, "t1", "run:t1:6").await;
    assert_eq!(projection["runs"][5]["status"], "completed");
    assert_eq!(
        crate::lock(&grok.opened_policies).last().unwrap()["runtimeMode"],
        "approval-required"
    );
}

#[tokio::test]
async fn fresh_codex_history_respects_the_stored_native_background_item_while_starting() {
    let db = TempDb::new("codex-durable-pending-recovery");
    let (engine, fake) = open_with(
        &db,
        FakeProvider::new("claudeAgent")
            .with_driver("codex")
            .with_history_injection(),
    );
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "first", "keep this context")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    dispatch(&engine, message("t1", "bad", "reject-encrypted-history")).await;
    let rejected = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(rejected["runs"][1]["status"], "failed");
    // A late native event was persisted before the recovery start; the current transport
    // has no live backlog signal. The run in 'starting' must not hide that saved work.
    let provider_thread = rejected["runs"][1]["providerThreadId"].clone();
    engine.inner().write(move |tx| {
        let now = tx.now().to_owned();
        tx.append(crate::store::Draft::new("t1","turn-item.updated",json!({
            "id":"background-from-old-native","threadId":"t1","runId":"run:t1:1","nodeId":null,
            "providerThreadId":provider_thread,"providerTurnId":"turn:run:t1:1","nativeItemRef":null,"parentItemId":null,"ordinal":111,
            "type":"command_execution","input":"still running","status":"running","title":null,"startedAt":now,"completedAt":null,"updatedAt":now
        })).payload_instance())?;
        Ok(())
    }).await.unwrap();
    assert!(
        !engine
            .inner()
            .live_thread("t1")
            .unwrap()
            .has_background_work()
    );
    dispatch(&engine, message("t1", "retry", "please continue")).await;
    let guarded = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(guarded["runs"][2]["status"], "failed");
    assert!(crate::lock(&fake.injected).is_empty());
    assert_eq!(
        guarded["thread"]["activeProviderThreadId"],
        rejected["thread"]["activeProviderThreadId"]
    );
}

#[tokio::test]
async fn antigravity_recovers_in_fresh_native_session_when_start_turn_loses_native_session() {
    let db = TempDb::new("antigravity-lost-session-on-start");
    let fake = FakeProvider::new("antigravity").with_driver("antigravity");
    let (engine, fake) = open_with(&db, fake);
    let mut created = create("t1", "create");
    created["modelSelection"] = json!({"instanceId": "antigravity", "model": "gemini-3"});
    dispatch(&engine, created).await;
    dispatch(&engine, message("t1", "m1", "first turn")).await;
    let first = run_to_end(&engine, "t1", "run:t1:1").await;
    let first_native = first["providerThreads"][0]["nativeThreadRef"]["nativeId"]
        .as_str()
        .unwrap()
        .to_owned();

    // The thread is already loaded in the live session, so turn 2 skips resume_thread and
    // hits a session/load error during start_turn (restarted ACP agent lost the trajectory).
    fake.fail_start_session_load_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    dispatch(&engine, message("t1", "m2", "second turn")).await;
    let second = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(second["runs"][1]["status"], "completed");
    let active_pt_id = second["thread"]["activeProviderThreadId"].as_str().unwrap();
    let active_pt = second["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pt| pt["id"] == active_pt_id)
        .unwrap();
    let second_native = active_pt["nativeThreadRef"]["nativeId"].as_str().unwrap();
    assert_ne!(second_native, first_native);
    assert!(
        second["turnItems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["runId"] == "run:t1:2"
                && item["type"] == "handoff"
                && item["title"] == "Recovered context"),
        "expected Recovered context handoff item: {:?}",
        second["turnItems"]
    );
    let prompts = crate::lock(&fake.prompts);
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("first turn"), "{prompts:?}");
    assert!(prompts[1].contains("second turn"), "{prompts:?}");
}

/// Upstream `resumeFellBack`: the replacement native thread has no accepted attempts, so Claude
/// opens it fresh instead of resuming a session that was never written.
#[tokio::test]
async fn lost_session_recovery_starts_the_replacement_native_thread_fresh() {
    let db = TempDb::new("claude-lost-session-on-start-fresh");
    let (engine, fake) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "m1", "first turn")).await;
    let first = run_to_end(&engine, "t1", "run:t1:1").await;
    let first_native = first["providerThreads"][0]["nativeThreadRef"]["nativeId"]
        .as_str()
        .unwrap()
        .to_owned();

    fake.fail_start_session_load_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    dispatch(&engine, message("t1", "m2", "second turn")).await;
    let second = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(second["runs"][1]["status"], "completed");
    let active_pt_id = second["thread"]["activeProviderThreadId"].as_str().unwrap();
    let active_pt = second["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pt| pt["id"] == active_pt_id)
        .unwrap();
    assert_ne!(
        active_pt["nativeThreadRef"]["nativeId"].as_str().unwrap(),
        first_native
    );
    assert_eq!(
        *crate::lock(&fake.native_has_turns),
        vec![Some(false), Some(false)]
    );
}

/// Upstream's `forgetProviderThreadLoaded` (#37610): a failed start can leave its native thread
/// gone, so the next start in the same live session asks the provider to resume it again.
#[tokio::test]
async fn a_failed_start_resumes_the_thread_again_at_the_next_start() {
    let db = TempDb::new("failed-start-forgets-load");
    let (engine, fake) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "m1", "first turn")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    dispatch(&engine, message("t1", "m2", "second turn")).await;
    run_to_end(&engine, "t1", "run:t1:2").await;
    let loaded = crate::lock(&fake.resumes).len();

    fake.fail_start_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    dispatch(&engine, message("t1", "m3", "third turn")).await;
    let failed = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(failed["runs"][2]["status"], "failed");
    assert_eq!(crate::lock(&fake.resumes).len(), loaded);

    dispatch(&engine, message("t1", "m4", "fourth turn")).await;
    let next = run_to_end(&engine, "t1", "run:t1:4").await;
    assert_eq!(next["runs"][3]["status"], "completed");
    assert_eq!(crate::lock(&fake.resumes).len(), loaded + 1);
}

#[tokio::test]
async fn antigravity_keeps_recovering_after_replacement_open_fails() {
    let db = TempDb::new("antigravity-replacement-open-fails");
    let fake = FakeProvider::new("antigravity").with_driver("antigravity");
    let (engine, fake) = open_with(&db, fake);
    let mut created = create("t1", "create");
    created["modelSelection"] = json!({"instanceId": "antigravity", "model": "gemini-3"});
    dispatch(&engine, created).await;
    dispatch(&engine, message("t1", "m1", "first turn")).await;
    let first = run_to_end(&engine, "t1", "run:t1:1").await;
    let first_native = first["providerThreads"][0]["nativeThreadRef"]["nativeId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Release the live session so turn 2 goes through resume_thread, which fails with
    // session/resume, and opening the replacement session also fails once.
    engine.inner().close_session("t1").await;
    fake.fail_resume_session_load_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    fake.fail_ensure_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    dispatch(&engine, message("t1", "m2", "second turn")).await;
    let second = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(second["runs"][1]["status"], "failed");
    assert_eq!(
        second["providerThreads"][0]["status"], "error",
        "abandoned native session must be marked error before replacement open"
    );

    // Retry (run 3) must immediately recover in a fresh native session instead of prompting
    // the abandoned native session again.
    dispatch(&engine, message("t1", "m3", "third turn")).await;
    let third = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(third["runs"][2]["status"], "completed");
    let active_pt_id = third["thread"]["activeProviderThreadId"].as_str().unwrap();
    let active_pt = third["providerThreads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pt| pt["id"] == active_pt_id)
        .unwrap();
    assert_ne!(
        active_pt["nativeThreadRef"]["nativeId"].as_str().unwrap(),
        first_native
    );
    let resumes = crate::lock(&fake.resumes);
    assert_eq!(
        resumes.len(),
        1,
        "retry must not attempt to resume the abandoned native session again: {resumes:?}"
    );
}

/// A delegated child whose original run (A) launched a Claude background command, settled,
/// and then ran a separate follow-up (B).
mod delayed {
    use super::*;
    use conn_provider::ProviderEvent;
    use conn_provider_support::ids::turn_item_from_item;
    use tokio::sync::mpsc::Sender;

    pub(super) const CHILD: &str = "thread:delegated-task:d1";
    pub(super) const ORIGINAL: &str = "node:delegated-task:d1";
    pub(super) const RUN_A: &str = "run:thread:delegated-task:d1:1";
    pub(super) const RUN_B: &str = "run:thread:delegated-task:d1:2";
    pub(super) const AT: &str = "2026-01-01T00:00:00.000Z";

    pub(super) struct Family {
        pub(super) engine: SqliteEngine,
        pub(super) fake: Arc<FakeProvider>,
        pub(super) child:
            Subscription<conn_contract::ThreadStreamItem, conn_contract::GetThreadProjectionError>,
        _db: TempDb,
    }

    /// A Claude command row as the adapter writes it for a `Bash` call with
    /// `run_in_background`: completed once the call returned, its task still running.
    pub(super) fn command_item(run: &str, provider_thread: &str, tool: &str) -> Value {
        json!({"id": turn_item_from_item("claudeAgent", tool), "threadId": CHILD, "runId": run,
            "nodeId": null, "providerThreadId": provider_thread, "providerTurnId": format!("turn:{run}"),
            "nativeItemRef": {"driver": "claudeAgent", "nativeId": tool, "strength": "strong"},
            "parentItemId": null, "ordinal": 0, "type": "command_execution",
            "input": "sleep 600 && date", "status": "completed", "title": null,
            "startedAt": AT, "completedAt": AT, "updatedAt": AT})
    }

    /// The roster entry Claude's `task_started` writes: the launching call and its row.
    pub(super) fn launched_task(task: &str, tool: &str) -> Value {
        json!({"taskId": task, "kind": "command", "description": "sleep 600",
            "nativeItemId": tool, "itemId": turn_item_from_item("claudeAgent", tool),
            "sourceThreadId": CHILD, "command": "sleep 600 && date"})
    }

    /// What `background_tasks_changed` alone knows of a task.
    pub(super) fn sparse_task(task: &str) -> Value {
        json!({"taskId": task, "kind": "command", "description": "sleep 600"})
    }

    impl Family {
        /// t1 runs and hangs, delegates `d1`, whose original run A hangs too.
        pub(super) async fn start(name: &str, provider: FakeProvider) -> Self {
            let db = TempDb::new(name);
            let (engine, fake) = open_with(&db, provider);
            hanging_parent(&engine).await;
            dispatch(&engine, delegate("d1", "hang", None)).await;
            let mut child = engine
                .subscribe_thread(from_json(json!({"threadId": CHILD})).unwrap())
                .await
                .unwrap();
            next(&mut child).await;
            until_provider_turn(&mut child).await;
            Self {
                engine,
                fake,
                child,
                _db: db,
            }
        }

        /// The live session's event channel (the child's session opened last).
        pub(super) fn events(&self) -> Sender<ProviderEvent> {
            crate::lock(&self.fake.last_events)
                .as_ref()
                .unwrap()
                .upgrade()
                .unwrap()
        }

        pub(super) async fn provider_thread(&self) -> Value {
            projection(&self.engine, CHILD).await["providerThreads"][0].clone()
        }

        pub(super) async fn send(&self, event: Value) {
            self.events().send(from_json(event).unwrap()).await.unwrap();
        }

        /// Waits for the next stored child event that `matches`.
        pub(super) async fn until(&mut self, matches: impl Fn(&Value) -> bool) -> Value {
            loop {
                let item = next(&mut self.child).await;
                if matches(&item["event"]) {
                    return item["event"].clone();
                }
            }
        }

        /// Writes `item` through the provider and waits until it is stored.
        pub(super) async fn item(&mut self, item: Value) {
            let id = item["id"].clone();
            self.send(json!({"type": "turn_item.updated", "turnItem": item}))
                .await;
            self.until(|e| e["type"] == "turn-item.updated" && e["payload"]["id"] == id)
                .await;
        }

        /// Sends the roster with `tasks` as the provider sends it (no run), from `session`
        /// when given, and returns the projected tasks once it is stored.
        pub(super) async fn roster_from(&mut self, tasks: Value, session: Option<&str>) -> Value {
            let mut thread = self.provider_thread().await;
            thread["pendingBackgroundTasks"] = tasks.clone();
            if let Some(session) = session {
                thread["providerSessionId"] = json!(session);
            }
            self.send(json!({"type": "provider_thread.updated", "providerThread": thread}))
                .await;
            self.until(|e| {
                e["type"] == "provider-thread.updated"
                    && e["payload"]["pendingBackgroundTasks"] == tasks
            })
            .await;
            self.tasks().await
        }

        pub(super) async fn roster(&mut self, tasks: Value) -> Value {
            self.roster_from(tasks, None).await
        }

        pub(super) async fn tasks(&self) -> Value {
            self.provider_thread().await["pendingBackgroundTasks"].clone()
        }

        /// Ends run `ordinal` as the provider does, after `text` as its last reply.
        pub(super) async fn settle(&mut self, ordinal: u64, run: &str, text: &str) {
            let provider_thread = self.provider_thread().await["id"].clone();
            let id = format!("{run}:final");
            self.send(json!({"type": "message.updated", "message": {
                "createdBy": "agent", "creationSource": "provider", "id": format!("message:{id}"),
                "threadId": CHILD, "runId": run, "nodeId": null, "role": "assistant", "text": text,
                "attachments": [], "streaming": false, "createdAt": AT, "updatedAt": AT}}))
                .await;
            self.item(json!({"id": format!("turn-item:{id}"), "threadId": CHILD, "runId": run,
                "nodeId": null, "providerThreadId": provider_thread, "providerTurnId": format!("turn:{run}"),
                "nativeItemRef": null, "parentItemId": null, "ordinal": 0, "status": "completed",
                "title": null, "startedAt": AT, "completedAt": AT, "updatedAt": AT,
                "type": "assistant_message", "messageId": format!("message:{id}"), "text": text,
                "streaming": false}))
                .await;
            self.send(json!({"type": "turn.terminal", "providerThreadId": provider_thread,
                "providerTurnId": format!("turn:{run}"), "runOrdinal": ordinal, "status": "completed",
                "threadDisposition": "reusable", "childTurnsContinue": true}))
                .await;
            run_to_end(&self.engine, CHILD, run).await;
        }

        /// Settles run A, so the original task reaches the parent, then starts follow-up B
        /// with `text` and waits until its provider turn runs.
        pub(super) async fn original_then_follow_up(&mut self, text: &str) {
            self.settle(1, RUN_A, "original done").await;
            let parent = until_projected(&self.engine, "t1", |p| {
                p["subagents"][0]["id"] == ORIGINAL && p["subagents"][0]["completedAt"].is_string()
            })
            .await;
            assert_eq!(parent["subagents"][0]["result"], "original done");
            self.start_follow_up(text).await;
        }

        /// Starts follow-up B with `text` and waits until its provider turn runs.
        pub(super) async fn start_follow_up(&mut self, text: &str) {
            dispatch(&self.engine, message(CHILD, "follow", text)).await;
            let turn = format!("turn:{RUN_B}");
            self.until(|e| {
                e["type"] == "provider-turn.updated"
                    && e["payload"]["id"] == turn
                    && e["payload"]["status"] == "running"
            })
            .await;
        }

        /// The parent's row of the follow-up task.
        pub(super) async fn follow_up(&self) -> Value {
            let parent = projection(&self.engine, "t1").await;
            let rows = parent["subagents"].as_array().unwrap();
            let rows: Vec<&Value> = rows.iter().filter(|r| r["id"] != ORIGINAL).collect();
            assert_eq!(rows.len(), 1, "{rows:?}");
            rows[0].clone()
        }

        /// The roster tasks of every provider-thread event stored for the child.
        pub(super) async fn raw_rosters(&self) -> Vec<Value> {
            self.engine
                .stored_events(0, 10_000)
                .await
                .unwrap()
                .iter()
                .filter(|e| {
                    e["event"]["type"] == "provider-thread.updated"
                        && e["event"]["threadId"] == CHILD
                })
                .map(|e| e["event"]["payload"]["pendingBackgroundTasks"].clone())
                .collect()
        }
    }

    pub(super) fn with_run(task: &Value, run: &str) -> Value {
        let mut task = task.clone();
        task["runId"] = json!(run);
        task
    }

    pub(super) fn awaited(task: &Value) -> Value {
        let mut task = task.clone();
        task["awaited"] = json!(true);
        task
    }
}

use delayed::{
    CHILD, Family, ORIGINAL, RUN_A, RUN_B, awaited, command_item, launched_task, sparse_task,
    with_run,
};

/// Doc 227 Phase 2E: a Claude command that run A launched first reaches the roster while a
/// separate follow-up B runs. It belongs to A, whether its launch evidence comes first or
/// follows a sparse entry, so B may wait on it and clear it without owning it, and B's result
/// reaches the parent while A's command stays on the child.
#[tokio::test(flavor = "current_thread")]
async fn delayed_claude_command_keeps_its_launch_run() {
    for sparse_first in [false, true] {
        let mut family = Family::start(
            &format!("delayed-claude-launch-run-{sparse_first}"),
            FakeProvider::new("claudeAgent"),
        )
        .await;
        let provider_thread = family.provider_thread().await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        family
            .item(command_item(RUN_A, &provider_thread, "toolu_launch"))
            .await;
        // The fake's `background-task-hang` lists `bg-1` with nothing but its id at B's start.
        family
            .original_then_follow_up(if sparse_first {
                "background-task-hang"
            } else {
                "hang"
            })
            .await;
        let launched = launched_task("bg-1", "toolu_launch");
        let mut sent = vec![];
        if sparse_first {
            // No evidence yet: the entry takes the active run, as before.
            let started = family
                .until(|e| {
                    e["type"] == "provider-thread.updated"
                        && e["payload"]["pendingBackgroundTasks"][0]["taskId"] == "bg-1"
                })
                .await;
            assert!(started["payload"]["pendingBackgroundTasks"][0]["nativeItemId"].is_null());
            sent.push(started["payload"]["pendingBackgroundTasks"].clone());
            let tasks = family.tasks().await;
            assert_eq!(tasks[0]["taskId"], "bg-1", "{tasks}");
            assert_eq!(tasks[0]["runId"], RUN_B, "{tasks}");
        }
        let tasks = family.roster(json!([launched])).await;
        sent.push(json!([launched]));
        assert_eq!(tasks, json!([with_run(&launched, RUN_A)]), "{sparse_first}");

        // B marks it, through the live session or as Claude's roster reports it.
        let marked = if sparse_first {
            let wait = family
                .engine
                .await_background_tasks(CHILD.into(), vec!["bg-1".into()], true)
                .await
                .unwrap();
            assert_eq!(wait.matched, ["bg-1"]);
            let marked = family
                .until(|e| {
                    e["type"] == "provider-thread.updated"
                        && e["payload"]["pendingBackgroundTasks"][0]["awaited"] == true
                })
                .await;
            sent.push(marked["payload"]["pendingBackgroundTasks"].clone());
            family.tasks().await
        } else {
            let marked = json!([awaited(&sparse_task("bg-1"))]);
            sent.push(marked.clone());
            family.roster(marked).await
        };
        assert_eq!(marked[0]["runId"], RUN_A, "{marked}");
        assert_eq!(marked[0]["awaited"], true);

        // B's own work ends: its result reaches the parent though A's command is awaited.
        family.settle(2, RUN_B, "follow-up done").await;
        let follow_up = family.follow_up().await;
        assert!(
            follow_up["completedAt"].is_string(),
            "B's result is held by A's command: {follow_up}"
        );
        assert_eq!(follow_up["status"], "completed");
        assert_eq!(follow_up["result"], "follow-up done");
        let child = projection(&family.engine, CHILD).await;
        let runs: Vec<_> = child["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["id"].clone(), r["delegatedTaskId"].clone()))
            .collect();
        assert_eq!(runs[1], (json!(RUN_B), follow_up["id"].clone()), "{runs:?}");
        // A's command still shows on the child, awaited, under A.
        let held = &child["providerThreads"][0]["pendingBackgroundTasks"];
        assert_eq!(held[0]["runId"], RUN_A, "{held}");
        assert_eq!(held[0]["awaited"], true);
        let shell = family
            .engine
            .inner()
            .db(|store| {
                let tx = store.tx()?;
                let row = crate::shell::thread_shell(&tx, CHILD);
                tx.rollback();
                row
            })
            .await
            .unwrap();
        assert_eq!(
            shell["pendingBackgroundTasks"][0]["taskId"], "bg-1",
            "{shell}"
        );

        // Clearing the wait leaves the owner as it is.
        let cleared = if sparse_first {
            let wait = family
                .engine
                .await_background_tasks(CHILD.into(), vec!["bg-1".into()], false)
                .await
                .unwrap();
            assert_eq!(wait.matched, ["bg-1"]);
            let cleared = family
                .until(|e| {
                    e["type"] == "provider-thread.updated"
                        && e["payload"]["pendingBackgroundTasks"][0]["taskId"] == "bg-1"
                        && e["payload"]["pendingBackgroundTasks"][0]["awaited"].is_null()
                })
                .await;
            sent.push(cleared["payload"]["pendingBackgroundTasks"].clone());
            family.tasks().await
        } else {
            let cleared = json!([sparse_task("bg-1")]);
            sent.push(cleared.clone());
            family.roster(cleared).await
        };
        assert_eq!(cleared[0]["runId"], RUN_A, "{cleared}");
        assert!(cleared[0]["awaited"].is_null());

        // A label never crosses a known session replacement.
        let replaced = json!([sparse_task("bg-1")]);
        sent.push(replaced.clone());
        let tasks = family
            .roster_from(replaced.clone(), Some("provider-session:replacement"))
            .await;
        assert_eq!(
            tasks, replaced,
            "no run is active, and A's label stays behind"
        );

        // The provider's events are stored as it sent them, in order: no run added.
        let raw = family.raw_rosters().await;
        let mut rest = raw.iter();
        for tasks in &sent {
            assert!(
                rest.any(|stored| stored == tasks),
                "{sparse_first}: {tasks} not stored as sent: {raw:?}"
            );
        }
    }
}

/// Control: a command B launched itself belongs to B. While B waits on it, B's result stays
/// with the child; once B clears the wait, the result reaches the parent.
#[tokio::test(flavor = "current_thread")]
async fn delayed_claude_command_of_the_follow_up_holds_its_result() {
    let mut family = Family::start(
        "delayed-claude-follow-up-command",
        FakeProvider::new("claudeAgent"),
    )
    .await;
    family.original_then_follow_up("background-task-hang").await;
    let provider_thread = family.provider_thread().await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    family
        .item(command_item(RUN_B, &provider_thread, "toolu_follow_up"))
        .await;
    let launched = launched_task("bg-1", "toolu_follow_up");
    let tasks = family.roster(json!([launched])).await;
    assert_eq!(tasks, json!([with_run(&launched, RUN_B)]));
    let wait = family
        .engine
        .await_background_tasks(CHILD.into(), vec!["bg-1".into()], true)
        .await
        .unwrap();
    assert_eq!(wait.matched, ["bg-1"]);
    family
        .until(|e| {
            e["type"] == "provider-thread.updated"
                && e["payload"]["pendingBackgroundTasks"][0]["awaited"] == true
        })
        .await;
    family.settle(2, RUN_B, "follow-up done").await;
    let follow_up = family.follow_up().await;
    assert!(follow_up["completedAt"].is_null(), "{follow_up}");
    let wait = family
        .engine
        .await_background_tasks(CHILD.into(), vec!["bg-1".into()], false)
        .await
        .unwrap();
    assert_eq!(wait.matched, ["bg-1"]);
    let parent = until_projected(&family.engine, "t1", |p| {
        p["subagents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] != ORIGINAL && r["completedAt"].is_string())
    })
    .await;
    let follow_up = family.follow_up().await;
    assert_eq!(follow_up["status"], "completed", "{parent}");
    assert_eq!(follow_up["result"], "follow-up done");
    assert_eq!(family.tasks().await[0]["runId"], RUN_B);
}

/// Control: without complete, consistent launch evidence a delayed entry keeps the earlier
/// rule (the active run), and a run the provider names stays.
#[tokio::test(flavor = "current_thread")]
async fn delayed_claude_command_without_launch_proof_keeps_the_active_run() {
    let mut family = Family::start(
        "delayed-claude-without-proof",
        FakeProvider::new("claudeAgent"),
    )
    .await;
    let provider_thread = family.provider_thread().await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    family
        .item(command_item(RUN_A, &provider_thread, "toolu_launch"))
        .await;
    // A tool row of another kind, and a row under the Claude id with another driver's ref.
    let mut tool = command_item(RUN_A, &provider_thread, "toolu_tool");
    tool["type"] = json!("dynamic_tool");
    tool["toolName"] = json!("Read");
    tool["input"] = json!({});
    family.item(tool).await;
    let mut foreign = command_item(RUN_A, &provider_thread, "toolu_foreign");
    foreign["nativeItemRef"]["driver"] = json!("codex");
    family.item(foreign).await;
    let mut weak = command_item(RUN_A, &provider_thread, "toolu_weak");
    weak["nativeItemRef"]["strength"] = json!("weak");
    family.item(weak).await;
    family.original_then_follow_up("hang").await;

    let explicit = with_run(&launched_task("explicit", "toolu_launch"), "run:named");
    assert_eq!(family.roster(json!([explicit])).await, json!([explicit]));
    let mut other_item = launched_task("other-item", "toolu_launch");
    other_item["itemId"] = json!("turn-item:another");
    let mut other_source = launched_task("other-source", "toolu_launch");
    other_source["sourceThreadId"] = json!("t1");
    let mut monitor = launched_task("monitor", "toolu_launch");
    monitor["kind"] = json!("monitor");
    for task in [
        other_item,
        other_source,
        monitor,
        launched_task("wrong-kind", "toolu_tool"),
        launched_task("wrong-driver", "toolu_foreign"),
        launched_task("weak", "toolu_weak"),
        launched_task("unknown", "toolu_missing"),
        sparse_task("absent"),
    ] {
        let tasks = family.roster(json!([task])).await;
        assert_eq!(tasks, json!([with_run(&task, RUN_B)]), "{task}");
    }
    // Two entries naming one call prove nothing about either.
    let first = launched_task("first", "toolu_launch");
    let second = launched_task("second", "toolu_launch");
    let tasks = family.roster(json!([first, second])).await;
    assert_eq!(
        tasks,
        json!([with_run(&first, RUN_B), with_run(&second, RUN_B)])
    );
}

/// Control: after the session is replaced, reused task and tool ids prove nothing: A's row
/// came from the earlier session.
#[tokio::test(flavor = "current_thread")]
async fn delayed_claude_command_after_a_session_change_keeps_the_active_run() {
    let mut family = Family::start(
        "delayed-claude-session-change",
        FakeProvider::new("claudeAgent"),
    )
    .await;
    let provider_thread = family.provider_thread().await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    family
        .item(command_item(RUN_A, &provider_thread, "toolu_launch"))
        .await;
    let launched = launched_task("bg-1", "toolu_launch");
    let tasks = family.roster(json!([launched])).await;
    assert_eq!(tasks, json!([with_run(&launched, RUN_A)]));
    family.settle(1, RUN_A, "original done").await;
    family.engine.inner().close_session(CHILD).await;
    assert_eq!(family.tasks().await, json!([]));
    family.start_follow_up("hang").await;
    let sessions: Vec<_> = projection(&family.engine, CHILD).await["providerSessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["id"].clone(), s["status"].clone()))
        .collect();
    assert_eq!(
        sessions,
        [
            (
                json!(format!("provider-session:{CHILD}:{RUN_A}")),
                json!("stopped")
            ),
            (
                json!(format!("provider-session:{CHILD}:{RUN_B}")),
                json!("ready")
            ),
        ],
        "B runs in a new session"
    );
    let tasks = family.roster(json!([launched])).await;
    assert_eq!(tasks, json!([with_run(&launched, RUN_B)]));
}

/// Control: another provider's roster keeps the earlier rule, whatever its rows say.
#[tokio::test(flavor = "current_thread")]
async fn delayed_claude_command_rule_leaves_other_providers_alone() {
    let mut family = Family::start(
        "delayed-claude-other-provider",
        FakeProvider::new("claudeAgent").with_driver("codex"),
    )
    .await;
    let provider_thread = family.provider_thread().await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut row = command_item(RUN_A, &provider_thread, "call_launch");
    row["id"] = json!(conn_provider_support::ids::turn_item_from_item(
        "codex",
        "call_launch"
    ));
    row["nativeItemRef"]["driver"] = json!("codex");
    family.item(row.clone()).await;
    family.original_then_follow_up("hang").await;
    let mut task = launched_task("bg-1", "call_launch");
    task["itemId"] = row["id"].clone();
    let tasks = family.roster(json!([task])).await;
    assert_eq!(tasks, json!([with_run(&task, RUN_B)]));
}

// ---- realtime voice ---------------------------------------------------------------------------
//
// The engine with the real Codex session on a scripted app-server. No model, no network.

const OFFER: &str = "v=0\r\na=ice-pwd:synthetic-offer-secret\r\n";
const ANSWER: &str = "v=0\r\na=ice-pwd:synthetic-answer-secret\r\n";

/// Answers calls at once and text turns with `pong` (a text with `hang` waits). The frames a
/// test writes to `emit` go out as if Codex sent them, also as late answers. While `stall`
/// exists, loads of a thread get no answer. `die` ends the process, which says `stderr` then.
const APP_SERVER: &str = r#"#!/bin/sh
emit() { printf '%s\n' "$1"; }
(while test -e "$0"; do
  if mv "$0.emit" "$0.sent" 2>/dev/null; then cat "$0.sent"; fi
  if mv "$0.die" "$0.died" 2>/dev/null; then cat "$0.stderr" >&2; kill -9 $$; fi
  sleep 0.02
done) &
trap "kill $!" EXIT
turns=0
threads=0
while IFS= read -r line; do
  # Before the line is logged: a test that saw the line may remove the file.
  stalled=no; test -e "$0.stall" && stalled=yes
  printf '%s\n' "$line" >> "$0.stdin"
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\).*/\1/p')
  thread=$(printf '%s' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) emit "{\"id\":$id,\"result\":{\"userAgent\":\"Conn/0.180.0 (x)\"}}" ;;
    *'"method":"initialized"'*) ;;
    *'"method":"config/read"'*) emit "{\"id\":$id,\"result\":{\"config\":{}}}" ;;
    *'"method":"thread/goal/get"'*) emit "{\"id\":$id,\"result\":{\"goal\":null}}" ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      test $stalled = yes && continue
      case "$line" in *thread/start*) threads=$((threads + 1)); thread="th$threads" ;; esac
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"$thread\",\"createdAt\":1,\"updatedAt\":2}}}" ;;
    *'"method":"thread/read"'*)
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"$thread\",\"model\":\"gpt-6-luna\"}}}" ;;
    *'"method":"turn/start"'*)
      turns=$((turns + 1))
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"text$turns\",\"startedAt\":null}}}"
      case "$line" in *hang*) continue ;; *die*) cat "$0.stderr" >&2; exit 3 ;; esac
      emit "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"$thread\",\"turnId\":\"text$turns\",\"item\":{\"type\":\"agentMessage\",\"id\":\"pong$turns\",\"text\":\"pong $turns\",\"phase\":\"final_answer\"}}}"
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$thread\",\"turn\":{\"id\":\"text$turns\",\"status\":\"completed\",\"completedAt\":3}}}" ;;
    *'"method":"turn/interrupt"'*'"die"'*) cat "$0.stderr" >&2; exit 3 ;;
    *'"method":"thread/realtime/start"'*)
      emit "{\"id\":$id,\"result\":{}}"
      emit "{\"method\":\"thread/realtime/started\",\"params\":{\"threadId\":\"$thread\",\"realtimeSessionId\":\"rt1\",\"version\":\"v3\"}}"
      emit "{\"method\":\"thread/realtime/sdp\",\"params\":{\"threadId\":\"$thread\",\"sdp\":\"v=0\\r\\na=ice-pwd:synthetic-answer-secret\\r\\n\"}}" ;;
    *'"method":"thread/realtime/stop"'*)
      emit "{\"id\":$id,\"result\":{}}"
      emit "{\"method\":\"thread/realtime/closed\",\"params\":{\"threadId\":\"$thread\",\"reason\":\"requested\"}}" ;;
    *'"id":'*) emit "{\"id\":$id,\"result\":{}}" ;;
  esac
done
"#;

struct Voice {
    db: TempDb,
    engine: SqliteEngine,
    clock: Arc<crate::ManualClock>,
}

type CallStream = tokio::sync::mpsc::Receiver<Result<Value, Value>>;

impl Voice {
    async fn open(name: &str) -> Self {
        Self::open_within(name, Duration::from_secs(20)).await
    }

    /// A call that has no answer within `limit` times out, and so does work a call left.
    async fn open_within(name: &str, limit: Duration) -> Self {
        let db = TempDb::new(&format!("voice-{name}"));
        let binary = db.0.join("codex");
        conn_support::test_util::executable(&binary, APP_SERVER).unwrap();
        let provider = conn_provider_codex::CodexProvider::new(
            "codex".into(),
            conn_provider_codex::CodexConfig {
                binary,
                home_path: Some(db.0.clone()),
                status_probe: false,
                voice_close_timeout: Duration::from_millis(500),
                model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
                ..Default::default()
            },
        );
        let clock = Arc::new(crate::ManualClock::at(1_800_000_000_000));
        let mut config = EngineConfig::new(db.path());
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.providers = vec![Arc::new(provider)];
        config.clock = clock.clone();
        config.idle_session = crate::IdleTimeout::After(Duration::from_secs(60));
        config.idle_max_hold = Duration::from_secs(60);
        config.voice_setup_timeout = limit;
        config.voice_work_timeout = limit;
        let engine = SqliteEngine::open(config).unwrap();
        std::fs::create_dir_all(ROOT).unwrap();
        let mut thread = create("t1", "create");
        thread["modelSelection"] = json!({"instanceId": "codex", "model": "gpt-6-luna"});
        dispatch(&engine, thread).await;
        Self { db, engine, clock }
    }

    async fn text(&self, command: &str, text: &str, run: &str) -> Value {
        dispatch(&self.engine, message("t1", command, text)).await;
        run_to_end(&self.engine, "t1", run).await
    }

    async fn start(&self, owner: u64) -> Result<CallStream, Value> {
        match self
            .engine
            .start_voice_call(owner, "t1".into(), OFFER.into())
            .await
        {
            Ok(items) => Ok(items),
            Err(EngineError::Rejected(error)) => Err(error),
            Err(EngineError::Internal(error)) => panic!("internal: {error}"),
        }
    }

    /// An answered call of `owner` and its id.
    async fn call(&self, owner: u64) -> (CallStream, String) {
        // As a client does: a session that still closes is busy for a moment.
        let mut items = timeout(Duration::from_secs(10), async {
            loop {
                match self.start(owner).await {
                    Ok(items) => return items,
                    Err(refused) => assert_eq!(refused["retryable"], true, "{refused}"),
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the thread is free");
        let accepted = item(&mut items).await;
        assert_eq!(accepted["type"], "accepted");
        let id = accepted["callId"].as_str().unwrap().to_owned();
        assert_eq!(
            item(&mut items).await,
            json!({"type": "answer", "callId": id, "answerSdp": ANSWER})
        );
        (items, id)
    }

    async fn refused(&self, command: Value) -> Value {
        match self.engine.dispatch(from_json(command).unwrap()).await {
            Err(EngineError::Rejected(error)) => to_json(&error),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Hands the frames over once the app-server took the ones before.
    async fn emit(&self, frames: &[Value]) {
        timeout(Duration::from_secs(5), async {
            while self.db.0.join("codex.emit").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the app-server takes the frames");
        let text: String = frames.iter().map(|f| format!("{f}\n")).collect();
        let part = self.db.0.join("codex.part");
        std::fs::write(&part, text).unwrap();
        std::fs::rename(part, self.db.0.join("codex.emit")).unwrap();
    }

    fn wire(&self, method: &str) -> Vec<Value> {
        std::fs::read_to_string(self.db.0.join("codex.stdin"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame["method"] == method)
            .collect()
    }

    async fn until(&self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        timeout(Duration::from_secs(10), async {
            loop {
                let view = projection(&self.engine, "t1").await;
                if done(&view) {
                    return view;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("not within 10 s: {what}"))
    }

    async fn finish(self) {
        self.engine.shutdown().await;
    }
}

async fn item(items: &mut CallStream) -> Value {
    timeout(Duration::from_secs(10), items.recv())
        .await
        .expect("a call item within 10 s")
        .expect("the stream is open")
        .expect("call items do not fail")
}

fn ended(call: &str, reason: &str) -> Value {
    json!({"type": "ended", "callId": call, "reason": reason})
}

fn frame(method: &str, params: Value) -> Value {
    let mut params = params;
    params["threadId"] = json!("th1");
    json!({"method": method, "params": params})
}

fn speech(id: &str, role: &str, text: &str) -> Value {
    frame(
        "thread/realtime/item/completed",
        json!({"item": {"type": "transcriptSegment", "id": id, "realtimeSessionId": "rt1",
            "role": role, "text": text}}),
    )
}

fn voice_turn(id: &str, status: Option<&str>) -> Value {
    match status {
        None => frame(
            "turn/started",
            json!({"turn": {"id": id, "status": "inProgress", "startedAt": 1}}),
        ),
        Some(status) => frame(
            "turn/completed",
            json!({"turn": {"id": id, "status": status, "completedAt": 3}}),
        ),
    }
}

fn project_show(turn: &str, status: &str) -> Value {
    let done = status == "completed";
    frame(
        if done {
            "item/completed"
        } else {
            "item/started"
        },
        json!({"turnId": turn, "item": {"type": "mcpToolCall", "id": format!("tool-{turn}"),
            "server": "orbit", "tool": "project-show", "arguments": {"project": "synthetic"},
            "status": status, "result": done.then(||
                json!({"content": [{"type": "text", "text": "synthetic project"}]}))}}),
    )
}

fn texts(view: &Value, role: &str) -> Vec<String> {
    view["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == role && m["notification"].is_null())
        .map(|m| m["text"].as_str().unwrap().to_owned())
        .collect()
}

fn items_of<'a>(view: &'a Value, kind: &str) -> Vec<&'a Value> {
    view["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == kind)
        .collect()
}

/// One connection's call has an idle thread until its teardown. People's sends are refused
/// meanwhile and go through once afterwards; other work waits; nothing of the signaling stays.
#[tokio::test]
async fn realtime_owner_lifetime() {
    let v = Voice::open("lifetime").await;
    v.text("first", "hello", "run:t1:1").await;
    let (mut items, id) = v.call(1).await;
    assert_eq!(v.wire("thread/start").len(), 1);
    assert_eq!(
        v.wire("thread/realtime/start")[0]["params"]["threadId"],
        "th1"
    );

    // The call holds its session past every idle limit.
    v.clock.advance(Duration::from_secs(3600));
    v.engine.release_idle_sessions().await;
    assert_eq!(v.engine.inner().live_count(), 1);

    // One call per thread, and only its own connection ends it.
    let busy = v.start(2).await.unwrap_err();
    assert_eq!(
        (&busy["reason"], &busy["retryable"]),
        (&json!("busy"), &json!(true))
    );
    let foreign = v.engine.stop_voice_call(2, "t1", &id);
    assert!(
        matches!(foreign, Err(EngineError::Rejected(e)) if e["reason"] == "not_owner"),
        "a foreign stop is refused"
    );
    let unknown = v
        .engine
        .stop_voice_call(1, "t1", "voice-call:other")
        .unwrap();
    assert_eq!(unknown, json!({"stopping": false}));
    v.engine.end_voice_calls(2);

    // What a person sends is refused before it is recorded.
    let send = message("t1", "typed", "typed during the call");
    let refusal = v.refused(send.clone()).await;
    assert_eq!(
        refusal["cause"],
        json!({"_tag": crate::THREAD_BUSY_ERROR, "threadId": "t1", "reason": "voice_call",
            "retryable": true})
    );
    for command in [
        json!({"type": "queue.resume", "commandId": "resume", "threadId": "t1"}),
        json!({"type": "thread.runtime-mode.set", "commandId": "mode", "threadId": "t1",
            "runtimeMode": "approval-required"}),
    ] {
        assert_eq!(v.refused(command).await["cause"]["retryable"], true);
    }
    // What an agent sends waits for the end of the call.
    let mut wake = message("t1", "agent", "from another agent");
    wake["createdBy"] = json!("agent");
    wake["creationSource"] = json!("mcp");
    dispatch(&v.engine, wake).await;
    let view = projection(&v.engine, "t1").await;
    assert_eq!(view["runs"].as_array().unwrap().len(), 2);
    assert_eq!(view["runs"][1]["status"], "queued");
    assert_eq!(texts(&view, "user"), ["hello", "from another agent"]);
    assert_eq!(v.wire("turn/start").len(), 1);
    assert!(items.try_recv().is_err(), "the call goes on");

    // Its own hang-up, twice. The waiting run starts, then the retried send, once.
    for _ in 0..2 {
        v.engine.stop_voice_call(1, "t1", &id).unwrap();
    }
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
    assert!(items.recv().await.is_none());
    assert_eq!(v.wire("thread/realtime/stop").len(), 1);
    run_to_end(&v.engine, "t1", "run:t1:2").await;
    dispatch(&v.engine, send.clone()).await;
    let view = run_to_end(&v.engine, "t1", "run:t1:3").await;
    dispatch(&v.engine, send).await;
    assert_eq!(view["runs"].as_array().unwrap().len(), 3);
    assert_eq!(v.wire("turn/start").len(), 3);

    // The connection goes away: by its id, or with its stream.
    let (mut items, id) = v.call(1).await;
    v.engine.end_voice_calls(1);
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
    let (items, _) = v.call(1).await;
    drop(items);
    timeout(Duration::from_secs(5), async {
        while v.wire("thread/realtime/stop").len() < 3 || v.engine.inner().voice.holds("t1") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a dropped stream hangs up");

    // The session ends under the call. The next call resumes the same native thread.
    let (mut items, id) = v.call(1).await;
    v.engine.inner().close_session("t1").await;
    assert_eq!(item(&mut items).await, ended(&id, "provider_lost"));
    let (mut items, id) = v.call(1).await;
    assert_eq!(v.wire("thread/resume").len(), 1);
    v.engine.stop_voice_call(1, "t1", &id).unwrap();
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));

    // An idle session is let go again after the call.
    evict(&v).await;

    // No signaling in what is stored or streamed to clients.
    let stored = format!(
        "{:?}{}",
        v.engine.test_events("t1").await,
        projection(&v.engine, "t1").await
    );
    assert!(!stored.contains("ice-pwd"));
    let bytes = std::fs::read(v.db.path()).unwrap();
    assert!(!bytes.windows(7).any(|w| w == b"ice-pwd"));
    v.finish().await;
}

/// A running turn, an active goal and threads that take no calls refuse, and stay as they are.
#[tokio::test]
async fn realtime_owner_lifetime_refuses_a_busy_or_unsupported_thread() {
    let v = Voice::open("busy").await;
    dispatch(&v.engine, message("t1", "long", "hang")).await;
    v.until("the turn runs", |view| {
        view["providerTurns"][0]["status"] == "running"
    })
    .await;
    assert_eq!(v.start(1).await.unwrap_err()["reason"], "busy");
    v.emit(&[voice_turn("text1", Some("completed"))]).await;
    let view = run_to_end(&v.engine, "t1", "run:t1:1").await;
    assert_eq!(view["runs"][0]["status"], "completed");

    let mut row = view["providerThreads"][0].clone();
    row["goal"] = json!({"objective": "Ship", "status": "active"});
    let goal = move |status: &'static str| {
        let mut row = row.clone();
        row["goal"]["status"] = json!(status);
        move |tx: &mut crate::store::Tx<'_>| {
            tx.append(crate::store::Draft::new(
                "t1",
                "provider-thread.updated",
                row,
            ))
        }
    };
    v.engine.inner().write(goal("active")).await.unwrap();
    assert_eq!(v.start(1).await.unwrap_err()["reason"], "busy");
    v.engine.inner().write(goal("paused")).await.unwrap();
    assert!(v.wire("thread/realtime/start").is_empty());

    for (thread, offer, reason) in [
        ("missing", OFFER.to_owned(), "not_found"),
        ("t1", " ".to_owned(), "invalid_offer"),
        (
            "t1",
            "v".repeat(conn_provider::voice::MAX_SDP_BYTES + 1),
            "invalid_offer",
        ),
    ] {
        let refused = v.engine.start_voice_call(1, thread.into(), offer).await;
        assert!(
            matches!(&refused, Err(EngineError::Rejected(e))
                if e["reason"] == reason && e["retryable"] == false),
            "{thread}: {reason}"
        );
    }
    let db = TempDb::new("voice-claude");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    let refused = engine.start_voice_call(1, "t1".into(), OFFER.into()).await;
    assert!(matches!(refused, Err(EngineError::Rejected(e)) if e["reason"] == "unsupported"));
    dispatch(&engine, message("t1", "still", "works")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    v.finish().await;
}

/// The seed a call sends: the thread's own recent visible words, bounded, and never stored.
#[tokio::test]
async fn realtime_initial_items() {
    let v = Voice::open("seed").await;
    let sent = |v: &Voice| v.wire("thread/realtime/start").last().unwrap()["params"].clone();
    // A thread that never ran: no items, and the call makes its native thread.
    let (items, _) = v.call(1).await;
    assert!(sent(&v).get("initialItems").is_none());
    assert_eq!(v.wire("thread/start").len(), 1);
    drop(items);
    v.until("the thread is free", |_| {
        !v.engine.inner().voice.holds("t1")
    })
    .await;

    v.text("first", "what is \u{e9}\u{1f600}?", "run:t1:1")
        .await;
    let mut agent = message("t1", "agent", "words of another thread");
    agent["createdBy"] = json!("agent");
    agent["creationSource"] = json!("mcp");
    dispatch(&v.engine, agent).await;
    run_to_end(&v.engine, "t1", "run:t1:2").await;
    v.text(
        "secret",
        "use api_key=sk-synthetic0123456789abcdef now",
        "run:t1:3",
    )
    .await;
    // Hidden or non-text rows of the same thread.
    v.engine
        .inner()
        .write(|tx| {
            let base = json!({"threadId": "t1", "runId": "run:t1:3", "nodeId": null,
                "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null,
                "parentItemId": null, "ordinal": 0, "status": "completed", "title": null,
                "startedAt": null, "completedAt": null, "updatedAt": "x"});
            for (id, extra) in [
                (
                    "r",
                    json!({"type": "reasoning", "text": "hidden thought", "streaming": false}),
                ),
                (
                    "n",
                    json!({"type": "notification", "summary": "hidden notice",
                    "source": {"kind": "command"}, "outcome": "completed"}),
                ),
                (
                    "d",
                    json!({"type": "dynamic_tool", "toolName": "x", "input": "hidden input",
                    "output": "hidden output"}),
                ),
            ] {
                let mut item = base.clone();
                item["id"] = json!(format!("item-{id}"));
                for (key, value) in extra.as_object().unwrap() {
                    item[key] = value.clone();
                }
                tx.append(crate::store::Draft::new("t1", "turn-item.updated", item))?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let before = v.engine.test_events("t1").await.len();
    let (items, _) = v.call(1).await;
    let seed = sent(&v)["initialItems"].clone();
    let said: Vec<(&str, &str)> = seed
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["role"].as_str().unwrap(), i["text"].as_str().unwrap()))
        .collect();
    assert_eq!(said[0], ("user", "what is \u{e9}\u{1f600}?"));
    assert_eq!(said[1], ("assistant", "pong 1"));
    assert_eq!(said[2], ("assistant", "pong 2"));
    assert_eq!(said[3].0, "user");
    assert!(said[3].1.starts_with("use api_key=") && !said[3].1.contains("synthetic0123"));
    assert_eq!(said[4], ("assistant", "pong 3"));
    assert_eq!(said.len(), 5, "{said:?}");
    drop(items);
    v.until("the thread is free", |_| {
        !v.engine.inner().voice.holds("t1")
    })
    .await;
    // Another call reads the same history and adds nothing to it.
    let (items, _) = v.call(1).await;
    assert_eq!(sent(&v)["initialItems"], seed);
    drop(items);
    v.until("the thread is free", |_| {
        !v.engine.inner().voice.holds("t1")
    })
    .await;
    let new = v.engine.test_events("t1").await.split_off(before);
    assert!(
        new.iter()
            .all(|(kind, _)| kind == "provider-thread.updated"),
        "{new:?}"
    );

    // Long messages of wide characters, then many: both ceilings hold, the last exchange stays.
    v.text(
        "long",
        &format!("long {}", "\u{1f600}".repeat(20_000)),
        "run:t1:4",
    )
    .await;
    for (count, name) in [(3, "few"), (140, "many")] {
        v.engine
            .inner()
            .write(move |tx| {
                for n in 0..count {
                    let text = if name == "few" {
                        "\u{e9}".repeat(9_000)
                    } else {
                        format!("m{n}")
                    };
                    tx.append(crate::store::Draft::new(
                        "t1",
                        "turn-item.updated",
                        json!({
                        "id": format!("item-{name}-{n}"), "threadId": "t1", "runId": null,
                        "nodeId": null, "providerThreadId": null, "providerTurnId": null,
                        "nativeItemRef": null, "parentItemId": null, "ordinal": 0,
                        "status": "completed", "title": null, "startedAt": null,
                        "completedAt": null, "updatedAt": "x", "type": "assistant_message",
                        "messageId": format!("m-{name}-{n}"), "text": text, "streaming": false}),
                    ))?;
                }
                Ok(())
            })
            .await
            .unwrap();
        let (items, _) = v.call(1).await;
        let seed = sent(&v)["initialItems"].as_array().unwrap().clone();
        let tokens: usize = seed
            .iter()
            .map(|i| conn_provider::voice::estimated_tokens(i["text"].as_str().unwrap()))
            .sum();
        assert!(tokens <= conn_provider::voice::MAX_SEED_TOKENS, "{tokens}");
        assert!(seed.len() <= conn_provider::voice::MAX_SEED_ITEMS);
        if name == "few" {
            assert!(
                tokens > conn_provider::voice::MAX_SEED_TOKENS - 100,
                "{tokens}"
            );
        } else {
            assert_eq!(seed.len(), 128);
            assert_eq!(seed[127]["text"], "m139");
        }
        drop(items);
        v.until("the thread is free", |_| {
            !v.engine.inner().voice.holds("t1")
        })
        .await;
    }
    v.finish().await;
}

/// A turn the call starts is one ordinary run with one tool result. It outlives the hang-up,
/// and text goes on afterwards on the same native thread.
#[tokio::test]
async fn realtime_handoff_once() {
    let v = Voice::open("handoff").await;
    v.text("first", "hello", "run:t1:1").await;
    let (mut items, id) = v.call(1).await;
    v.emit(&[
        speech("e1", "user", "show the project"),
        voice_turn("v1", None),
        frame(
            "thread/realtime/item/completed",
            json!({"item": {"type": "turnInputAccepted", "id": "a1", "realtimeSessionId": "rt1",
                "handoff_id": "h1", "mode": "start", "input": "<wrapped>hidden instructions",
                "input_item_id": "in1", "source_event_ids": ["e1"], "turn_id": "v1"}}),
        ),
        project_show("v1", "inProgress"),
    ])
    .await;
    let view = v
        .until("the voice run shows its tool", |view| {
            items_of(view, "dynamic_tool").len() == 1
        })
        .await;
    assert_eq!(view["runs"].as_array().unwrap().len(), 2);
    assert_eq!(view["runs"][1]["status"], "running");

    // An agent's message and a second spoken request wait behind it; the spoken one is first.
    let mut wake = message("t1", "agent", "from another agent");
    wake["createdBy"] = json!("agent");
    wake["creationSource"] = json!("mcp");
    wake["dispatchMode"] = json!({"type": "queue_after_active"});
    dispatch(&v.engine, wake).await;
    v.emit(&[voice_turn("v2", None)]).await;
    let view = v
        .until("the second voice run waits", |view| {
            view["runs"][3]["status"] == "queued"
        })
        .await;
    assert_eq!(view["runs"][2]["status"], "queued");
    v.emit(&[
        project_show("v1", "completed"),
        project_show("v1", "completed"),
        voice_turn("v1", Some("completed")),
        voice_turn("v1", Some("completed")),
        speech("e2", "assistant", "It is a synthetic project."),
    ])
    .await;
    v.until("the second voice run", |view| {
        view["runs"][3]["status"] == "running"
    })
    .await;
    // The hang-up leaves the accepted turn running.
    v.engine.stop_voice_call(1, "t1", &id).unwrap();
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
    assert!(v.wire("turn/interrupt").is_empty());
    let view = projection(&v.engine, "t1").await;
    assert_eq!(view["runs"][3]["status"], "running");
    assert_eq!(view["runs"][2]["status"], "queued");
    v.emit(&[voice_turn("v2", Some("interrupted"))]).await;
    run_to_end(&v.engine, "t1", "run:t1:3").await;
    let view = v.text("after", "and in text?", "run:t1:5").await;

    let statuses: Vec<&Value> = view["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["status"])
        .collect();
    assert_eq!(
        statuses,
        [
            "completed",
            "completed",
            "completed",
            "interrupted",
            "completed"
        ]
    );
    let tools = items_of(&view, "dynamic_tool");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["runId"], "run:t1:2");
    assert_eq!(tools[0]["status"], "completed");
    let spoken = items_of(&view, "user_message")
        .into_iter()
        .filter(|i| i["text"] == "show the project")
        .collect::<Vec<_>>();
    assert_eq!(spoken.len(), 1);
    assert_eq!(spoken[0]["runId"], "run:t1:2");
    let notice = items_of(&view, "notification");
    assert_eq!(notice.len(), 2);
    assert!(spoken[0]["ordinal"].as_i64() < notice[0]["ordinal"].as_i64());
    assert_eq!(
        texts(&view, "assistant")
            .iter()
            .filter(|t| *t == "It is a synthetic project.")
            .count(),
        1
    );
    assert!(!view.to_string().contains("hidden instructions"));
    // Only text went out as turns, all on the one native thread.
    let sent: Vec<String> = v
        .wire("turn/start")
        .iter()
        .map(|t| {
            assert_eq!(t["params"]["threadId"], "th1");
            t["params"]["input"][0]["text"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(sent, ["hello", "from another agent", "and in text?"]);
    assert_eq!(
        v.wire("thread/start").len() + v.wire("thread/resume").len(),
        1
    );
    v.finish().await;
}

/// Speech without a turn is stored once, needs no run, and keeps its place in both stores.
#[tokio::test]
async fn realtime_direct_tail_once() {
    let v = Voice::open("tail").await;
    v.text("first", "hello", "run:t1:1").await;
    let (mut items, id) = v.call(1).await;
    v.emit(&[
        speech("e1", "user", "same words"),
        speech("e1", "user", "same words"),
        speech("e2", "user", "same words"),
        speech("e3", "assistant", "a synthetic reply"),
    ])
    .await;
    v.until("the speech", |view| texts(view, "assistant").len() == 2)
        .await;
    v.engine.stop_voice_call(1, "t1", &id).unwrap();
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
    assert_eq!(v.wire("turn/start").len(), 1, "a hang-up calls no model");
    let view = v.text("after", "and in text?", "run:t1:2").await;
    assert_eq!(view["runs"].as_array().unwrap().len(), 2);
    assert_eq!(
        texts(&view, "user"),
        ["hello", "same words", "same words", "and in text?"]
    );
    assert_eq!(
        texts(&view, "assistant"),
        ["pong 1", "a synthetic reply", "pong 2"]
    );
    let source = rusqlite::Connection::open(v.db.path()).unwrap();
    let (turns, _) = crate::turn_store::extract_v2_thread_turns(&source, "t1", false).unwrap();
    let said: Vec<String> = turns
        .iter()
        .flat_map(|t| &t.items)
        .map(|i| i.text.clone())
        .filter(|t| !t.is_empty())
        .collect();
    assert_eq!(
        said,
        [
            "hello",
            "pong 1",
            "same words",
            "same words",
            "a synthetic reply",
            "and in text?",
            "pong 2"
        ]
    );
    v.finish().await;
}

/// The idle session is let go, once the call's last moment has passed.
async fn evict(v: &Voice) {
    timeout(Duration::from_secs(5), async {
        while v.engine.inner().live_count() > 0 {
            v.clock.advance(Duration::from_secs(3600));
            v.engine.release_idle_sessions().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an idle session is let go after a call");
}

/// Until the call's thread is free again.
async fn freed(v: &Voice, thread: &str) {
    timeout(Duration::from_secs(5), async {
        while v.engine.inner().voice.holds(thread) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the call frees its thread");
}

/// Everything stored of or sent to clients about `t1`: events, projection, a replay for a new
/// subscriber, and the database files.
async fn durable(v: &Voice) -> Vec<u8> {
    let mut stream = v
        .engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    let mut all = format!(
        "{:?}{}{}",
        v.engine.test_events("t1").await,
        projection(&v.engine, "t1").await,
        next(&mut stream).await
    )
    .into_bytes();
    for file in ["engine.sqlite", "engine.sqlite-wal"] {
        all.extend(std::fs::read(v.db.0.join(file)).unwrap_or_default());
    }
    all
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// The call's id and descriptions are for its owner's stream. A session that the call opens,
/// cold or after an eviction, leaves no trace of them for anyone else.
#[tokio::test]
async fn realtime_signaling_is_never_stored() {
    let v = Voice::open("transient").await;
    for round in ["cold", "evicted"] {
        let (mut items, id) = v.call(1).await;
        assert_eq!(
            v.engine.stop_voice_call(1, "t1", &id).unwrap(),
            json!({"stopping": true})
        );
        assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
        let unique = id.strip_prefix("voice-call:").unwrap();
        let durable = durable(&v).await;
        for needle in [id.as_str(), unique, "ice-pwd"] {
            assert!(!holds(&durable, needle), "{round}: {needle} is stored");
        }
        evict(&v).await;
    }
    assert_eq!(v.wire("thread/resume").len(), 1);
    v.finish().await;
}

/// A subagent at work has no run of its own, and its parent's session follows it. A call on it
/// is busy, and the parent still hears how it ends.
#[tokio::test]
async fn realtime_owner_lifetime_leaves_a_working_native_child_alone() {
    let v = Voice::open("child").await;
    dispatch(&v.engine, message("t1", "spawn", "hang")).await;
    v.until("the turn runs", |view| {
        view["providerTurns"][0]["status"] == "running"
    })
    .await;
    let child_turn = |method: &str, status: &str| {
        json!({"method": method, "params": {"threadId": "ch1",
            "turn": {"id": "ct1", "status": status, "startedAt": 1, "completedAt": 4}}})
    };
    v.emit(&[
        frame(
            "item/started",
            json!({"turnId": "text1", "item": {"type": "subAgentActivity", "id": "a1",
                "kind": "started", "agentThreadId": "ch1", "agentPath": "/root/helper"}}),
        ),
        child_turn("turn/started", "inProgress"),
        voice_turn("text1", Some("completed")),
    ])
    .await;
    let view = v
        .until("the child works alone", |view| {
            view["runs"][0]["status"] == "completed"
                && view["subagents"][0]["status"] == "running"
                && view["subagents"][0]["childThreadId"].is_string()
        })
        .await;
    let child = view["subagents"][0]["childThreadId"]
        .as_str()
        .unwrap()
        .to_owned();
    timeout(Duration::from_secs(5), async {
        while projection(&v.engine, &child).await["providerTurns"][0]["status"] != "running" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the child's turn runs");

    let refused = v.engine.start_voice_call(1, child, OFFER.into()).await;
    assert!(
        matches!(&refused, Err(EngineError::Rejected(e))
            if e["reason"] == "busy" && e["retryable"] == true),
        "{refused:?}"
    );
    assert!(v.wire("thread/resume").is_empty());
    assert!(v.wire("thread/realtime/start").is_empty());
    v.emit(&[child_turn("turn/completed", "completed")]).await;
    v.until("the parent hears of the end", |view| {
        view["subagents"][0]["status"] == "completed"
    })
    .await;
    v.finish().await;
}

/// Until Codex loaded the thread there is no call yet, but the thread is held. Hanging up,
/// going away and the deadline each free it, start nothing late, and leave other threads' work
/// alone.
#[tokio::test]
async fn realtime_owner_lifetime_ends_a_stalled_load() {
    let v = Voice::open_within("stall", Duration::from_secs(3)).await;
    // Another thread works on the same app-server throughout.
    let mut other = create("t2", "create-2");
    other["modelSelection"] = json!({"instanceId": "codex", "model": "gpt-6-luna"});
    dispatch(&v.engine, other).await;
    dispatch(&v.engine, message("t2", "work", "hang")).await;
    timeout(Duration::from_secs(5), async {
        while projection(&v.engine, "t2").await["providerTurns"][0]["status"] != "running" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the other thread works");

    let stall = v.db.0.join("codex.stall");
    for (load, loads_before) in [("thread/start", 1), ("thread/resume", 0)] {
        let calls = v.wire("thread/realtime/start").len();
        for (n, way) in ["hangs up", "disconnects", "waits"].into_iter().enumerate() {
            std::fs::write(&stall, "").unwrap();
            let mut items = v.start(1).await.expect("the thread is free");
            let id = item(&mut items).await["callId"]
                .as_str()
                .unwrap()
                .to_owned();
            timeout(Duration::from_secs(5), async {
                while v.wire(load).len() <= loads_before + n {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the load is under way");
            let request = v.wire(load).pop().unwrap()["id"].clone();
            match way {
                "hangs up" => {
                    v.engine.stop_voice_call(1, "t1", &id).unwrap();
                    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
                }
                "disconnects" => drop(items),
                _ => assert_eq!(item(&mut items).await, ended(&id, "timed_out")),
            }
            freed(&v, "t1").await;
            // The thread takes text at once: nothing waits for the load.
            assert_eq!(projection(&v.engine, "t1").await["runs"], json!([]));
            // The load's late answer starts no call.
            std::fs::remove_file(&stall).unwrap();
            v.emit(&[
                json!({"id": request, "result": {"thread": {"id": "late", "createdAt": 1,
                "updatedAt": 2}}}),
            ])
            .await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(v.wire("thread/realtime/start").len(), calls);
        }
        // A thread that a given-up start still made is unloaded again. A resumed one is t1's.
        let unloaded = || {
            let frames = v.wire("thread/unsubscribe");
            let late = |f: &&Value| f["params"]["threadId"] == "late";
            frames.iter().filter(late).count()
        };
        timeout(Duration::from_secs(5), async {
            while unloaded() < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{}",
                std::fs::read_to_string(v.db.0.join("codex.stdin")).unwrap()
            )
        });
        assert_eq!(unloaded(), 3);
        // A clean retry.
        let (mut items, id) = v.call(1).await;
        assert_eq!(v.wire("thread/realtime/start").len(), calls + 1);
        v.engine.stop_voice_call(1, "t1", &id).unwrap();
        assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
        v.engine.inner().close_session("t1").await;
    }
    assert_eq!(v.wire("initialize").len(), 1, "one app-server all along");
    v.emit(&[
        json!({"method": "turn/completed", "params": {"threadId": "th1",
        "turn": {"id": "text1", "status": "completed", "completedAt": 3}}}),
    ])
    .await;
    let view = run_to_end(&v.engine, "t2", "run:t2:1").await;
    assert_eq!(view["runs"][0]["status"], "completed");
    v.finish().await;
}

/// A settled thread stays settled while its user talks in it. Its cleanup waits for the end of
/// the call, not for the end of each request.
#[tokio::test]
async fn realtime_handoff_once_keeps_the_call_on_a_settled_thread() {
    let v = Voice::open("settled").await;
    v.text("first", "hello", "run:t1:1").await;
    dispatch(
        &v.engine,
        json!({"type": "thread.settle", "commandId": "settle", "threadId": "t1"}),
    )
    .await;
    timeout(Duration::from_secs(5), async {
        while v.engine.inner().live_count() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("settling closes the session");
    let (mut items, id) = v.call(1).await;
    for (n, turn) in ["v1", "v2"].into_iter().enumerate() {
        v.emit(&[
            speech(&format!("e{n}"), "user", "a synthetic request"),
            voice_turn(turn, None),
            project_show(turn, "completed"),
            voice_turn(turn, Some("completed")),
        ])
        .await;
        run_to_end(&v.engine, "t1", &format!("run:t1:{}", n + 2)).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(items.try_recv().is_err(), "the call goes on after {turn}");
        assert_eq!(v.engine.inner().live_count(), 1);
    }
    assert_eq!(v.wire("thread/realtime/start").len(), 1);
    v.engine.stop_voice_call(1, "t1", &id).unwrap();
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
    timeout(Duration::from_secs(5), async {
        while v.engine.inner().live_count() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the settled thread's session closes after the call");
    let view = projection(&v.engine, "t1").await;
    assert_eq!(view["thread"]["settledOverride"], "settled");
    assert_eq!(items_of(&view, "dynamic_tool").len(), 2);

    // Settling it again, as an explicit act, still ends a call.
    dispatch(
        &v.engine,
        json!({"type": "thread.unsettle", "commandId": "unsettle", "threadId": "t1",
            "reason": "user"}),
    )
    .await;
    let (mut items, id) = v.call(1).await;
    dispatch(
        &v.engine,
        json!({"type": "thread.settle", "commandId": "settle-2", "threadId": "t1"}),
    )
    .await;
    assert_eq!(item(&mut items).await, ended(&id, "provider_lost"));
    v.finish().await;
}

/// Talking on while a request is at work: only the words that a turn accepted join its run.
#[tokio::test]
async fn realtime_direct_tail_once_beside_running_work() {
    let v = Voice::open("beside").await;
    let (mut items, id) = v.call(1).await;
    v.emit(&[
        speech("asked", "user", "show the project"),
        voice_turn("v1", None),
        project_show("v1", "inProgress"),
    ])
    .await;
    v.until("the voice run works", |view| {
        items_of(view, "dynamic_tool").len() == 1
    })
    .await;
    v.emit(&[
        speech("aside", "user", "nice weather"),
        speech("reply", "assistant", "It is."),
        frame(
            "thread/realtime/item/completed",
            json!({"item": {"type": "turnInputAccepted", "id": "a1", "realtimeSessionId": "rt1",
                "handoff_id": "h1", "mode": "start", "input": "x", "input_item_id": "in1",
                "source_event_ids": ["asked"], "turn_id": "v1"}}),
        ),
        project_show("v1", "completed"),
        voice_turn("v1", Some("completed")),
    ])
    .await;
    let view = run_to_end(&v.engine, "t1", "run:t1:1").await;
    v.engine.stop_voice_call(1, "t1", &id).unwrap();
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
    for (text, run) in [
        ("show the project", json!("run:t1:1")),
        ("nice weather", Value::Null),
        ("It is.", Value::Null),
    ] {
        for rows in ["messages", "turnItems"] {
            let rows: Vec<&Value> = view[rows]
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["text"] == text)
                .collect();
            assert_eq!(rows.len(), 1, "{text}");
            assert_eq!(rows[0]["runId"], run, "{text}");
        }
    }
    // The events name no run either.
    let stored: Vec<Value> = v
        .engine
        .stored_events(0, 1000)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e["event"].clone())
        .filter(|e| {
            ["nice weather", "It is."].contains(&e["payload"]["text"].as_str().unwrap_or(""))
        })
        .collect();
    assert_eq!(stored.len(), 4);
    assert!(
        stored
            .iter()
            .all(|e| e["runId"].is_null() && e["nodeId"].is_null()),
        "{stored:?}"
    );
    v.finish().await;
}

/// A voice request that fails says so without the provider's words, which can quote the
/// signaling: not in history, and not in the log.
#[tokio::test]
async fn realtime_handoff_failure_keeps_the_providers_words_out() {
    let marker = "synthetic-diagnostic a=ice-pwd:synthetic-quoted";
    // The log is the process's stderr.
    if let Some(log) =
        in_own_process("provider_sessions::realtime_handoff_failure_keeps_the_providers_words_out")
    {
        for needle in ["synthetic-diagnostic", "ice-pwd"] {
            assert!(!holds(&log, needle), "{needle} is logged");
        }
        return;
    }
    let v = Voice::open("failure").await;
    std::fs::write(v.db.0.join("codex.stderr"), format!("Error: {marker}\n")).unwrap();
    let (items, _) = v.call(1).await;
    let error = json!({"message": marker, "additionalDetails": marker,
        "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": 503}}});
    let mut retry = frame(
        "error",
        json!({"turnId": "v1", "willRetry": true, "error": error}),
    );
    retry["params"]["error"]["message"] = json!(format!("{marker} 2/5"));
    let mut failed = voice_turn("v1", Some("failed"));
    failed["params"]["turn"]["error"] = error.clone();
    let mut tool = project_show("v1", "failed");
    tool["method"] = json!("item/completed");
    tool["params"]["item"]["error"] = json!({"message": marker});
    v.emit(&[
        frame(
            "mcpServer/startupStatus/updated",
            json!({"name": "helper", "status": "failed",
            "error": marker}),
        ),
        voice_turn("v1", None),
        tool,
        retry,
        frame(
            "error",
            json!({"turnId": "v1", "willRetry": false, "error": error}),
        ),
        failed,
    ])
    .await;
    let view = run_to_end(&v.engine, "t1", "run:t1:1").await;
    assert_eq!(view["runs"][0]["status"], "failed");
    let failure = &items_of(&view, "error").last().unwrap()["failure"];
    assert_eq!(failure["code"], "responseStreamDisconnected", "{failure}");

    drop(items);
    freed(&v, "t1").await;
    // The app-server dies while a voice turn works, and as one starts.
    for (run, adopted) in [(2, true), (3, false)] {
        let (items, _) = v.call(1).await;
        v.emit(&[voice_turn(&format!("v{run}"), None)]).await;
        if adopted {
            v.until("the request runs", |view| {
                view["runs"][run - 1]["status"] == "running"
                    && view["providerTurns"][run - 1]["status"] == "running"
            })
            .await;
        } else {
            v.until("the request is noticed", |view| {
                view["runs"][run - 1].is_object()
            })
            .await;
        }
        std::fs::write(v.db.0.join("codex.die"), "").unwrap();
        let view = run_to_end(&v.engine, "t1", &format!("run:t1:{run}")).await;
        assert_eq!(view["runs"][run - 1]["status"], "failed");
        drop(items);
        freed(&v, "t1").await;
    }

    // A text turn on a process that carried a call: its last words are not shown either.
    let (items, _) = v.call(1).await;
    drop(items);
    freed(&v, "t1").await;
    let view = v.text("dies", "die", "run:t1:4").await;
    assert_eq!(view["runs"][3]["status"], "failed");
    let durable = durable(&v).await;
    for needle in ["synthetic-diagnostic", "ice-pwd"] {
        assert!(!holds(&durable, needle), "{needle} is stored");
    }
    v.finish().await;
}

/// `turnInputAccepted` of the call's words for `turn`.
fn accepts(turn: &str, words: &str) -> Value {
    frame(
        "thread/realtime/item/completed",
        json!({"item": {"type": "turnInputAccepted", "id": format!("accept-{turn}"),
            "realtimeSessionId": "rt1", "handoff_id": "h", "mode": "start", "input": "x",
            "input_item_id": "in", "source_event_ids": [words], "turn_id": turn}}),
    )
}

async fn closes(v: &Voice) {
    timeout(Duration::from_secs(5), async {
        while v.engine.inner().live_count() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the settled thread's session closes");
}

async fn settle(v: &Voice, command: &str) {
    dispatch(
        &v.engine,
        json!({"type": "thread.settle", "commandId": command, "threadId": "t1"}),
    )
    .await;
}

/// Codex accepted a request, the caller hangs up, and only then Codex starts on it. The thread
/// is at work all along: the request gets its one run, on a settled thread too, and everything
/// else waits for it.
#[tokio::test]
async fn realtime_handoff_once_accepted_before_the_hang_up() {
    let v = Voice::open("accepted").await;
    v.text("first", "hello", "run:t1:1").await;
    for (round, settled) in [(0, true), (1, false)] {
        if settled {
            settle(&v, "settle").await;
            closes(&v).await;
        } else {
            dispatch(
                &v.engine,
                json!({"type": "thread.unsettle", "commandId": "unsettle", "threadId": "t1",
                    "reason": "user"}),
            )
            .await;
        }
        let turn = format!("v{round}");
        let (mut items, id) = v.call(1).await;
        v.emit(&[
            speech(&format!("e{round}"), "user", &format!("request {round}")),
            accepts(&turn, &format!("e{round}")),
        ])
        .await;
        v.until("the words", |view| {
            texts(view, "user").contains(&format!("request {round}"))
        })
        .await;
        v.engine.stop_voice_call(1, "t1", &id).unwrap();
        assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            v.engine.inner().live_count(),
            1,
            "the session stays for the request"
        );
        assert!(v.wire("turn/interrupt").is_empty());
        let before = v.wire("turn/start").len();
        let next_run = |view: &Value| view["runs"].as_array().unwrap().len();
        let runs = next_run(&projection(&v.engine, "t1").await);
        if !settled {
            // Neither another call nor new text overtakes it.
            assert_eq!(v.start(1).await.unwrap_err()["reason"], "busy");
            dispatch(&v.engine, message("t1", "typed", "typed after the call")).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(v.wire("turn/start").len(), before);
        }
        v.emit(&[
            voice_turn(&turn, None),
            project_show(&turn, "completed"),
            voice_turn(&turn, Some("completed")),
        ])
        .await;
        let expected = runs + if settled { 1 } else { 2 };
        let view = v
            .until("all runs end", |view| {
                let runs = view["runs"].as_array().unwrap();
                runs.len() == expected && runs.iter().all(|r| r["status"] == "completed")
            })
            .await;
        let shown = items_of(&view, "dynamic_tool")
            .iter()
            .filter(|i| i["nativeItemRef"]["nativeId"] == format!("tool-{turn}"))
            .count();
        assert_eq!(shown, 1);
        let linked: Vec<&Value> = items_of(&view, "user_message")
            .into_iter()
            .filter(|i| i["text"] == format!("request {round}"))
            .collect();
        assert_eq!(linked.len(), 1);
        assert!(linked[0]["runId"].is_string());
        // Only the typed text was ever sent as a turn.
        assert_eq!(v.wire("turn/start").len(), before + usize::from(!settled));
        if settled {
            closes(&v).await;
        }
    }
    v.finish().await;
}

/// The wait for accepted work ends: with a Stop, with the provider, with a settle, and in time. What
/// Codex starts after a Stop is stopped and shows no run.
#[tokio::test]
async fn realtime_handoff_once_accepted_work_that_never_runs() {
    for way in ["stop", "loss", "settle", "expiry"] {
        let limit = Duration::from_secs(if way == "expiry" { 3 } else { 20 });
        let v = Voice::open_within(&format!("never-{way}"), limit).await;
        v.text("first", "hello", "run:t1:1").await;
        let (mut items, id) = v.call(1).await;
        v.emit(&[speech("e1", "user", "a request"), accepts("v1", "e1")])
            .await;
        v.until("the words", |view| texts(view, "user").len() == 2)
            .await;
        v.engine.stop_voice_call(1, "t1", &id).unwrap();
        assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
        assert_eq!(v.start(1).await.unwrap_err()["reason"], "busy");
        match way {
            "stop" => {
                dispatch(
                    &v.engine,
                    json!({"type": "thread.stop", "commandId": "stop", "threadId": "t1"}),
                )
                .await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                v.emit(&[voice_turn("v1", None)]).await;
                timeout(Duration::from_secs(5), async {
                    while v.wire("turn/interrupt").is_empty() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the late turn is stopped");
                v.emit(&[voice_turn("v1", Some("interrupted"))]).await;
            }
            "loss" => {
                std::fs::write(v.db.0.join("codex.stderr"), "").unwrap();
                std::fs::write(v.db.0.join("codex.die"), "").unwrap();
            }
            "settle" => {
                settle(&v, "settle").await;
                closes(&v).await;
            }
            // The text below waits behind it, and not for ever.
            _ => {}
        }
        let view = v.text("after", "and in text?", "run:t1:2").await;
        assert_eq!(view["runs"].as_array().unwrap().len(), 2, "{way}");
        assert_eq!(view["runs"][1]["status"], "completed", "{way}");
        v.finish().await;
    }
}

/// The last words of a call on a settled thread are committed after its close: they are stored
/// before the thread's session goes.
#[tokio::test]
async fn realtime_direct_tail_once_on_a_settled_thread() {
    let v = Voice::open("settled-tail").await;
    v.text("first", "hello", "run:t1:1").await;
    settle(&v, "settle").await;
    closes(&v).await;
    let (mut items, id) = v.call(1).await;
    v.engine.stop_voice_call(1, "t1", &id).unwrap();
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
    v.emit(&[speech("e1", "assistant", "goodbye")]).await;
    v.until("the last words", |view| {
        texts(view, "assistant").contains(&"goodbye".to_owned())
    })
    .await;
    closes(&v).await;
    v.finish().await;
}

/// A provider that answers other work but no new thread: given-up loads are remembered, so that
/// a thread one still makes is unloaded. Their number is bounded: past it a call is refused.
#[tokio::test]
async fn realtime_owner_lifetime_bounds_given_up_loads() {
    let v = Voice::open_within("bounded", Duration::from_secs(2)).await;
    let mut other = create("t2", "create-2");
    other["modelSelection"] = json!({"instanceId": "codex", "model": "gpt-6-luna"});
    dispatch(&v.engine, other).await;
    dispatch(&v.engine, message("t2", "work", "hang")).await;
    timeout(Duration::from_secs(5), async {
        while projection(&v.engine, "t2").await["providerTurns"][0]["status"] != "running" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the other thread works");
    std::fs::write(v.db.0.join("codex.stall"), "").unwrap();
    let mut accepted = 0;
    let refused = loop {
        let mut items = match v.start(1).await {
            Ok(items) => items,
            Err(refused) => break refused,
        };
        accepted += 1;
        assert!(accepted <= 32, "given-up loads grow without a bound");
        let id = item(&mut items).await["callId"]
            .as_str()
            .unwrap()
            .to_owned();
        timeout(Duration::from_secs(5), async {
            while v.wire("thread/start").len() < accepted + 1 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the load is under way");
        match accepted {
            1 | 2 => assert_eq!(item(&mut items).await, ended(&id, "timed_out")),
            n if n % 2 == 0 => drop(items),
            _ => {
                v.engine.stop_voice_call(1, "t1", &id).unwrap();
            }
        }
        freed(&v, "t1").await;
    };
    let given_up = || {
        let provider = v.engine.inner().providers.resolve("codex").unwrap();
        provider.abandoned_loads()
    };
    assert_eq!((accepted, given_up()), (32, 32));
    assert_eq!(
        (&refused["reason"], &refused["retryable"]),
        (&json!("busy"), &json!(true))
    );
    let starts = v.wire("thread/start");
    assert_eq!(starts.len(), accepted + 1, "a refused call sends nothing");
    assert_eq!(
        projection(&v.engine, "t2").await["providerTurns"][0]["status"],
        "running"
    );

    // The answers come after all: every thread they made is unloaded, and a call works again.
    std::fs::remove_file(v.db.0.join("codex.stall")).unwrap();
    let late: Vec<Value> = starts[1..]
        .iter()
        .enumerate()
        .map(|(n, start)| {
            json!({"id": start["id"], "result": {"thread": {"id": format!("late{n}"),
                "createdAt": 1, "updatedAt": 2}}})
        })
        .collect();
    v.emit(&late).await;
    timeout(Duration::from_secs(10), async {
        while v.wire("thread/unsubscribe").len() < accepted {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("every late thread is unloaded");
    assert_eq!(given_up(), 0);
    let (mut items, id) = v.call(1).await;
    v.engine.stop_voice_call(1, "t1", &id).unwrap();
    assert_eq!(item(&mut items).await, ended(&id, "hung_up"));
    assert_eq!(v.wire("initialize").len(), 1, "one app-server all along");
    v.finish().await;
}
