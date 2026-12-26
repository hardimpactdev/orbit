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
