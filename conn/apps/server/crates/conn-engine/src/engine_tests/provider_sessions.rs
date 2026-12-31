use super::*;

async fn saved_wake(engine: &SqliteEngine, generation: &str) {
    let mut wake = provider_wake("saved", "prior command output");
    let p = projection(engine, "t1").await;
    let thread = &p["providerThreads"][0];
    wake["providerContinuation"] = json!({"generation":generation, "providerThreadId":thread["id"],
        "providerSessionId":thread["providerSessionId"], "providerInstanceId":thread["providerInstanceId"],
        "completions":[{"taskId":"build","outcome":"completed"}]});
    assert!(engine.inner().dispatch_value(wake).await.is_ok());
}

#[tokio::test]
async fn a_fresh_context_cancels_the_previous_conversations_wake() {
    let db = TempDb::new("fresh-stale-wake");
    let (engine, fake) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "start", "first")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    let held = gate(&engine).await;
    dispatch(&engine, fresh_message("t1", "clear", "fresh", json!({}))).await;
    saved_wake(&engine, "held").await;
    drop(held);
    let p = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(run_for(&p, "saved")["status"], "cancelled");
    assert_eq!(*crate::lock(&fake.prompts), ["first", "fresh"]);
    assert!(
        !crate::lock(&fake.calls)
            .iter()
            .any(|c| c.starts_with("replay "))
    );
}

#[tokio::test]
async fn a_failed_provider_allows_replay_but_holds_a_lost_buffers_prompt() {
    for (generation, late) in [("held", false), ("lost", false), ("lost", true)] {
        let db = TempDb::new("failed-replay");
        let (engine, fake) = open(&db);
        dispatch(&engine, create("t1", "create")).await;
        dispatch(&engine, message("t1", "start", "first")).await;
        run_to_end(&engine, "t1", "run:t1:1").await;
        let held = gate(&engine).await;
        dispatch(&engine, message("t1", "fail", "fail")).await;
        if !late {
            saved_wake(&engine, generation).await;
        }
        drop(held);
        run_to_end(&engine, "t1", "run:t1:2").await;
        if late {
            saved_wake(&engine, generation).await;
        }
        let p = if generation == "held" {
            run_to_end(&engine, "t1", "run:t1:3").await
        } else {
            settled_statuses(&db, "provider-turn.start").await;
            projection(&engine, "t1").await
        };
        let wake = run_for(&p, "saved");
        assert_eq!(*crate::lock(&fake.prompts), ["first", "fail"]);
        if generation == "held" {
            assert_eq!(wake["status"], "completed");
        } else {
            assert_eq!(wake["status"], "queued");
            assert_eq!(wake["queueHeld"], true);
            assert_eq!(
                outbox_statuses(&db, "provider-turn.start").last().unwrap(),
                "cancelled"
            );
            dispatch(
                &engine,
                json!({"type":"queue.resume","commandId":"resume","threadId":"t1"}),
            )
            .await;
            let resumed = run_to_end(&engine, "t1", "run:t1:3").await;
            assert_eq!(run_for(&resumed, "saved")["status"], "completed");
            assert!(crate::lock(&fake.prompts)[2].contains("prior command output"));
        }
    }
}

#[tokio::test]
async fn a_failed_provider_hold_does_not_open_a_replacement_session_for_replay_only() {
    let db = TempDb::new("failed-replay-closed-session");
    let (engine, fake) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "start", "first")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    dispatch(&engine, message("t1", "fail", "fail")).await;
    run_to_end(&engine, "t1", "run:t1:2").await;
    // Close the originating live session and arm a resume failure before a late
    // replay-only wake arrives: the held wake must stay queued without opening a new session.
    let before_sessions = fake.sessions.load(std::sync::atomic::Ordering::SeqCst);
    engine.inner().close_session("t1").await;
    fake.fail_resume_session_load_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    saved_wake(&engine, "held").await;
    settled_statuses(&db, "provider-turn.start").await;
    let p = projection(&engine, "t1").await;
    let wake = run_for(&p, "saved");
    assert_eq!(wake["status"], "queued");
    assert_eq!(wake["queueHeld"], true);
    assert_eq!(
        fake.sessions.load(std::sync::atomic::Ordering::SeqCst),
        before_sessions
    );
    assert!(crate::lock(&fake.resumes).is_empty());
    assert_eq!(*crate::lock(&fake.prompts), ["first", "fail"]);
}

#[tokio::test]
async fn a_permission_only_wake_cancels_when_its_session_exits_without_evidence() {
    for evict in [false, true] {
        let db = TempDb::new("permission-only-wake");
        let (engine, fake) = open(&db);
        dispatch(&engine, create("t1", "create")).await;
        let mut stream = engine
            .subscribe_thread(from_json(json!({"threadId":"t1"})).unwrap())
            .await
            .unwrap();
        next(&mut stream).await;
        dispatch(&engine, message("t1", "first", "hang-complete")).await;
        until_provider_turn(&mut stream).await;
        let held = gate(&engine).await;
        let tx = crate::lock(&fake.last_events)
            .as_ref()
            .unwrap()
            .upgrade()
            .unwrap();
        let thread = provider_thread_of_t1(&engine).await;
        tx.send(
            from_json(json!({
                "type": "continuation.requested",
                "threadId": "t1",
                "providerThreadId": thread,
                "detail": null,
                "notification": null,
                "delivery": {"live_replay": {"generation": "held", "completions": []}}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        engine.inner().events_stored("t1").await;
        fake.finish_turn.notify_one();
        run_to_end(&engine, "t1", "run:t1:1").await;
        let before_sessions = fake.sessions.load(std::sync::atomic::Ordering::SeqCst);
        if evict {
            engine.inner().close_session("t1").await;
        }
        drop(held);
        let done = run_to_end(&engine, "t1", "run:t1:2").await;
        assert_eq!(
            done["runs"][1]["status"],
            if evict { "cancelled" } else { "completed" }
        );
        assert_eq!(*crate::lock(&fake.prompts), ["hang-complete"]);
        assert_eq!(
            fake.sessions.load(std::sync::atomic::Ordering::SeqCst),
            before_sessions
        );
        assert_eq!(
            crate::lock(&fake.calls)
                .iter()
                .any(|c| c.starts_with("replay ")),
            !evict
        );
    }
}

#[tokio::test]
async fn shutdown_during_unsent_wake_resume_preserves_the_original_held_message() {
    let db = TempDb::new("shutdown-unsent-wake");
    {
        let (engine, fake) = open(&db);
        dispatch(&engine, create("t1", "create")).await;
        dispatch(&engine, message("t1", "start", "first")).await;
        run_to_end(&engine, "t1", "run:t1:1").await;
        let (entered, loading) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        *crate::lock(&fake.resume_gate) = Some((entered, held));
        fake.stop_before_prompt
            .store(true, std::sync::atomic::Ordering::SeqCst);
        saved_wake(&engine, "lost").await;
        timeout(STREAM_ITEM_LIMIT, loading).await.unwrap().unwrap();
        engine.begin_shutdown();
        drop(release);
        engine.shutdown().await;
        assert_eq!(*crate::lock(&fake.prompts), ["first"]);
    }
    let (engine, fake) = open(&db);
    let p = projection(&engine, "t1").await;
    let wake = run_for(&p, "saved");
    assert_eq!(wake["status"], "queued");
    assert_eq!(wake["queueHeld"], true);
    assert_eq!(wake["id"], "run:t1:2");
    dispatch(
        &engine,
        json!({"type":"queue.resume","commandId":"resume","threadId":"t1"}),
    )
    .await;
    let done = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(run_for(&done, "saved")["status"], "completed");
    assert_eq!(crate::lock(&fake.prompts).len(), 1);
    assert!(crate::lock(&fake.prompts)[0].contains("prior command output"));
}

#[tokio::test]
async fn queued_completion_only_replays_on_its_own_session_and_generation() {
    for (generation, evict, replayed) in [
        ("held", false, true),
        ("cleared", false, false),
        ("held", true, false),
    ] {
        let db = TempDb::new("queued-completion");
        let (engine, fake) = open(&db);
        dispatch(&engine, create("t1", "create")).await;
        let mut stream = engine
            .subscribe_thread(from_json(json!({"threadId":"t1"})).unwrap())
            .await
            .unwrap();
        next(&mut stream).await;
        dispatch(&engine, message("t1", "first", "hang-complete")).await;
        until_provider_turn(&mut stream).await;
        let gate = gate(&engine).await;
        let tx = crate::lock(&fake.last_events)
            .as_ref()
            .unwrap()
            .upgrade()
            .unwrap();
        let thread = provider_thread_of_t1(&engine).await;
        tx.send(from_json(json!({
            "type":"continuation.requested", "threadId":"t1", "providerThreadId":thread,
            "detail":"build failed", "notification":{"source":{"kind":"command"},"outcome":"failed","summary":"Build"},
            "delivery":{"live_replay":{"generation":generation,"completions":[{"taskId":"build-1","outcome":"failed","exitCode":2,"output":"missing dependency"}]}}
        })).unwrap()).await.unwrap();
        engine.inner().events_stored("t1").await;
        tx.send(from_json(json!({"type":"continuation.updated","generation":generation,
            "output":"build failed during linking","completions":[{"taskId":"build-2","outcome":"failed","output":"link error"}]})).unwrap()).await.unwrap();
        tx.send(
            from_json(
                json!({"type":"continuation.updated","generation":"obsolete",
            "output":"foreign","completions":[]}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        engine.inner().events_stored("t1").await;
        let queued = projection(&engine, "t1").await;
        assert_eq!(queued["runs"].as_array().unwrap().len(), 2);
        assert_eq!(queued["runs"][1]["status"], "queued");
        let msg = &queued["runs"][1]["userMessageId"];
        let origin = &queued["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| &m["id"] == msg)
            .unwrap()["providerContinuation"];
        assert_eq!(origin["output"], "build failed during linking");
        assert_eq!(origin["completions"].as_array().unwrap().len(), 2);
        assert_eq!(origin["generation"], generation);
        assert_eq!(origin["providerThreadId"], thread);
        fake.finish_turn.notify_one();
        run_to_end(&engine, "t1", "run:t1:1").await;
        if evict {
            engine.inner().close_session("t1").await;
        }
        drop(gate);
        let done = run_to_end(&engine, "t1", "run:t1:2").await;
        assert_eq!(done["runs"][1]["status"], "completed");
        assert_eq!(&done["runs"][1]["userMessageId"], msg);
        assert_eq!(done["runs"][1]["providerThreadId"], thread);
        assert_eq!(
            crate::lock(&fake.calls)
                .iter()
                .any(|c| c.starts_with("replay ")),
            !evict
        );
        let prompts = crate::lock(&fake.prompts);
        assert_eq!(prompts.len(), if replayed { 1 } else { 2 });
        if !replayed {
            for part in [
                "build-1",
                "missing dependency",
                "build failed during linking",
                "link error",
                "\"exitCode\":2",
            ] {
                assert!(prompts[1].contains(part), "{prompts:?}");
            }
        }
        assert_eq!(crate::lock(&fake.resumes).len(), usize::from(evict));
    }
}

#[tokio::test]
async fn a_queued_follow_up_reopens_only_before_prompt_submission() {
    for unsent in [true, false] {
        let db = TempDb::new("queued-session-loss");
        let (engine, fake) = open(&db);
        dispatch(&engine, create("t1", "create")).await;
        let mut stream = engine
            .subscribe_thread(from_json(json!({"threadId":"t1"})).unwrap())
            .await
            .unwrap();
        next(&mut stream).await;
        dispatch(&engine, message("t1", "first", "hang-complete")).await;
        until_provider_turn(&mut stream).await;
        let text = if unsent {
            "send once"
        } else {
            "coldstart-gated"
        };
        dispatch(&engine, queued("second", text)).await;
        let (started, entered) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        if unsent {
            fake.stop_before_prompt
                .store(true, std::sync::atomic::Ordering::SeqCst);
        } else {
            *crate::lock(&fake.start_turn_gate) = Some((started, wait));
        }
        fake.finish_turn.notify_one();
        if !unsent {
            entered.await.unwrap();
            drop(release);
        }
        let done = run_to_end(&engine, "t1", "run:t1:2").await;
        assert_eq!(
            done["runs"][1]["status"],
            if unsent { "completed" } else { "failed" }
        );
        assert_eq!(done["runs"][1]["userMessageId"], "message:second");
        assert_eq!(
            done["runs"][1]["providerThreadId"],
            done["runs"][0]["providerThreadId"]
        );
        assert_eq!(done["providerThreads"].as_array().unwrap().len(), 1);
        assert_eq!(crate::lock(&fake.resumes).len(), usize::from(unsent));
        assert_eq!(
            crate::lock(&fake.prompts)
                .iter()
                .filter(|s| *s == text)
                .count(),
            1
        );
        if unsent {
            assert_eq!(
                done["providerThreads"][0]["providerSessionId"],
                "provider-session:t1:run:t1:2:reopen"
            );
            assert!(
                crate::lock(&fake.calls)
                    .iter()
                    .any(|s| s == "unsent run:t1:2 message:second")
            );
        }
    }
}

#[tokio::test]
async fn stop_during_unsent_resume_holds_the_queue_and_prevents_delivery() {
    let db = TempDb::new("stop-unsent-resume");
    let (engine, fake) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "first", "hello")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    let (entered, loading) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel();
    *crate::lock(&fake.resume_gate) = Some((entered, held));
    fake.stop_before_prompt
        .store(true, std::sync::atomic::Ordering::SeqCst);
    dispatch(&engine, message("t1", "second", "unsent")).await;
    timeout(STREAM_ITEM_LIMIT, loading).await.unwrap().unwrap();
    dispatch(&engine, queued("third", "held")).await;
    dispatch(&engine, stop("t1", "stop")).await;
    let _ = release.send(());
    assert_eq!(
        settled_statuses(&db, "provider-turn.start").await,
        ["succeeded", "succeeded"]
    );
    let p = projection(&engine, "t1").await;
    assert_eq!(run_of(&p, "run:t1:2")["status"], "interrupted");
    assert_eq!(run_of(&p, "run:t1:3")["queueHeld"], true);
    assert_eq!(*crate::lock(&fake.prompts), ["hello"]);
}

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

mod realtime_owner_lifetime {
    use super::*;
    use crate::{StartVoiceCall, VoiceCallEvent, VoiceCallRefusal};
    use conn_provider::ProviderEvent;
    use conn_provider::realtime::{CallEnd, Sdp};

    type Call = Subscription<VoiceCallEvent, VoiceCallRefusal>;

    const SECRET: &str = "synthetic-ice-pwd";

    fn call(engine: &SqliteEngine, owner: u64, id: &str, thread: &str, kind: &str) -> Call {
        engine.start_voice_call(StartVoiceCall {
            owner,
            call_id: id.into(),
            thread_id: thread.into(),
            offer: Sdp::new(format!("v=0\r\ns={kind}\r\na=ice-pwd:{SECRET}\r\n")),
        })
    }

    async fn heard(call: &mut Call) -> Result<VoiceCallEvent, VoiceCallRefusal> {
        timeout(Duration::from_secs(5), call.recv())
            .await
            .expect("the call says something")
            .expect("the call's stream is open")
    }

    async fn answered(call: &mut Call) {
        let answer = heard(call).await;
        let Ok(VoiceCallEvent::Answer(sdp)) = &answer else {
            panic!("no answer: {answer:?}")
        };
        assert_eq!(sdp.expose(), "v=0\r\ns=answer native-1\r\n");
        assert!(!format!("{answer:?}").contains("native-1"));
    }

    async fn ended(call: &mut Call) -> CallEnd {
        let end = heard(call).await;
        let Ok(VoiceCallEvent::Ended(reason)) = end else {
            panic!("no end: {end:?}")
        };
        assert!(call.recv().await.is_none(), "nothing follows the end");
        reason
    }

    /// The refusal of a person's command, which must be retryable.
    async fn in_call(engine: &SqliteEngine, command: Value) {
        let Err(EngineError::Rejected(error)) = engine.dispatch(from_json(command).unwrap()).await
        else {
            panic!("the call keeps the command out")
        };
        let error = to_json(&error);
        assert_eq!(
            error["cause"],
            json!({"_tag": crate::IN_VOICE_CALL_ERROR, "threadId": "t1", "retryable": true})
        );
    }

    /// A Codex thread `t1` whose first turn ended, on a clock the test moves.
    async fn codex(db: &TempDb) -> (SqliteEngine, Arc<FakeProvider>, Arc<crate::ManualClock>) {
        codex_in(db, ROOT, false).await
    }

    async fn codex_in(
        db: &TempDb,
        root: &str,
        checkpoints: bool,
    ) -> (SqliteEngine, Arc<FakeProvider>, Arc<crate::ManualClock>) {
        let clock = Arc::new(crate::ManualClock::at(1_800_000_000_000));
        let codex = Arc::new(
            FakeProvider::new("codex")
                .with_driver("codex")
                .with_shared_runtime(),
        );
        let mut config = EngineConfig::new(db.path());
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: root.into(),
        }];
        config.checkpoints = checkpoints;
        config.clock = clock.clone();
        config.providers = vec![Arc::new(FakeProvider::new("claudeAgent")), codex.clone()];
        config.idle_session = crate::IdleTimeout::After(Duration::from_secs(60));
        let engine = SqliteEngine::open(config).unwrap();
        let mut created = create("t1", "create");
        created["modelSelection"] = json!({"instanceId": "codex", "model": "m"});
        created["projectId"] = json!(SqliteEngine::project_id_for(root));
        dispatch(&engine, created).await;
        dispatch(&engine, message("t1", "first", "hello")).await;
        run_to_end(&engine, "t1", "run:t1:1").await;
        (engine, codex, clock)
    }

    fn said(codex: &FakeProvider, what: &str) -> usize {
        crate::lock(&codex.calls)
            .iter()
            .filter(|call| *call == what)
            .count()
    }

    #[tokio::test]
    async fn one_call_holds_the_thread_until_its_owner_ends_it() {
        let db = TempDb::new("voice-owner");
        let (engine, codex, clock) = codex(&db).await;
        let mut first = call(&engine, 1, "c", "t1", "one");
        answered(&mut first).await;
        assert_eq!(said(&codex, "call native-1"), 1);

        // Another client is busy, and cannot stop this one, even by the same call id.
        let mut other = call(&engine, 2, "c", "t1", "two");
        assert_eq!(heard(&mut other).await, Err(VoiceCallRefusal::Busy));
        assert_eq!(
            engine.stop_voice_call(2, "t1", "c"),
            Err(VoiceCallRefusal::NotOwner)
        );
        // The idle reaper leaves the session of a silent call alone.
        clock.advance(Duration::from_secs(3600));
        engine.release_idle_sessions().await;
        assert_eq!(engine.inner().live_count(), 1);
        assert_eq!(said(&codex, "hang up"), 0);

        engine.stop_voice_call(1, "t1", "c").unwrap();
        engine.stop_voice_call(1, "t1", "c").unwrap();
        assert_eq!(ended(&mut first).await, CallEnd::Stopped);
        assert_eq!(said(&codex, "hang up"), 1);

        // A repeated stop for the ended call reaches neither the next call nor a turn.
        let mut second = call(&engine, 1, "d", "t1", "three");
        answered(&mut second).await;
        engine.stop_voice_call(1, "t1", "c").unwrap();
        // Codex ends that one on its own, and one more starts at once.
        codex.end_calls(CallEnd::Failed);
        assert_eq!(ended(&mut second).await, CallEnd::Failed);
        let mut third = call(&engine, 1, "e", "t1", "four");
        answered(&mut third).await;
        assert_eq!(said(&codex, "hang up"), 1);

        // The client leaves: its stream closes, and the call with it.
        drop(third);
        timeout(Duration::from_secs(5), async {
            while engine.inner().voice_calls.holds("t1") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a disconnect frees the thread");
        assert_eq!(said(&codex, "hang up"), 2);
        engine.stop_voice_call(1, "t1", "e").unwrap();
        dispatch(&engine, message("t1", "after", "still here")).await;
        let view = run_to_end(&engine, "t1", "run:t1:2").await;
        assert_eq!(view["runs"][1]["status"], "completed");

        // The call was never written down, nor its SDP.
        let events = format!("{:?}", engine.test_events("t1").await);
        for hidden in [SECRET, "answer native-1", "ice-pwd"] {
            assert!(!events.contains(hidden), "{hidden}");
        }
    }

    #[tokio::test]
    async fn a_call_starts_on_a_released_session_and_ends_while_it_starts() {
        let db = TempDb::new("voice-resumed");
        let (engine, codex, clock) = codex(&db).await;
        clock.advance(Duration::from_secs(3600));
        engine.release_idle_sessions().await;
        assert_eq!(engine.inner().live_count(), 0);
        crate::lock(&codex.resumes).clear();

        let mut starting = call(&engine, 1, "c", "t1", "silent");
        timeout(Duration::from_secs(5), async {
            while said(&codex, "call native-1") == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the call reaches the resumed native thread");
        assert_eq!(*crate::lock(&codex.resumes), ["native-1 m"]);
        engine.stop_voice_call(1, "t1", "c").unwrap();
        assert_eq!(ended(&mut starting).await, CallEnd::Stopped);

        // A stop that comes before the call is even admitted counts as well.
        let mut early = call(&engine, 1, "d", "t1", "silent");
        engine.stop_voice_call(1, "t1", "d").unwrap();
        assert_eq!(ended(&mut early).await, CallEnd::Stopped);
        assert_eq!(said(&codex, "call native-1"), 1, "Codex never hears it");

        // Archiving closes the session under a running call.
        let mut last = call(&engine, 1, "e", "t1", "again");
        answered(&mut last).await;
        dispatch(
            &engine,
            json!({"type": "thread.archive", "commandId": "archive", "threadId": "t1"}),
        )
        .await;
        assert_eq!(ended(&mut last).await, CallEnd::Lost);
        let mut gone = call(&engine, 1, "f", "t1", "again");
        assert_eq!(
            heard(&mut gone).await,
            Err(VoiceCallRefusal::ThreadNotFound)
        );
    }

    #[tokio::test]
    async fn text_and_calls_keep_each_other_out_and_the_queue_waits() {
        let db = TempDb::new("voice-queue");
        let (engine, codex, _) = codex(&db).await;
        // A running turn, then a running goal, keep a call out and go on.
        dispatch(&engine, message("t1", "hang", "hang")).await;
        let mut busy = call(&engine, 1, "c", "t1", "one");
        assert_eq!(heard(&mut busy).await, Err(VoiceCallRefusal::Busy));
        let mut later = message_with(
            "t1",
            "later",
            "later",
            json!({"type": "queue_after_active"}),
            None,
        );
        later["messageId"] = json!("message:later");
        dispatch(&engine, later).await;
        // Stop holds the queue: that message waits for the user.
        dispatch(
            &engine,
            json!({"type": "thread.stop", "commandId": "stop", "threadId": "t1"}),
        )
        .await;
        run_to_end(&engine, "t1", "run:t1:2").await;
        let queued = |view: &Value| {
            let run = &view["runs"][2];
            (run["status"].clone(), run["queueHeld"].clone())
        };
        let before = queued(&projection(&engine, "t1").await);
        assert_eq!(before, (json!("queued"), json!(true)));

        let mut held = call(&engine, 1, "c", "t1", "one");
        answered(&mut held).await;

        let prompts = crate::lock(&codex.prompts).len();
        in_call(&engine, message("t1", "during", "during")).await;
        in_call(
            &engine,
            json!({"type": "queue.resume", "commandId": "resume", "threadId": "t1"}),
        )
        .await;
        in_call(
            &engine,
            json!({"type": "queued-run.start", "commandId": "now", "threadId": "t1", "runId": "run:t1:3"}),
        )
        .await;
        // Work nobody typed queues behind the call instead.
        let mut wake = message("t1", "wake", "from an agent");
        wake["createdBy"] = json!("agent");
        wake["creationSource"] = json!("mcp");
        dispatch(&engine, wake).await;
        let during = projection(&engine, "t1").await;
        assert_eq!(queued(&during), before);
        assert_eq!(during["runs"][3]["status"], "queued");
        assert_eq!(during["runs"].as_array().unwrap().len(), 4);
        assert_eq!(crate::lock(&codex.prompts).len(), prompts);

        engine.stop_voice_call(1, "t1", "c").unwrap();
        assert_eq!(ended(&mut held).await, CallEnd::Stopped);
        let after = run_to_end(&engine, "t1", "run:t1:4").await;
        assert_eq!(after["runs"][3]["status"], "completed");
        assert_eq!(queued(&after), before);
        // The refused message was not recorded: the same command goes through now.
        dispatch(&engine, message("t1", "during", "during")).await;
        let sent = run_to_end(&engine, "t1", "run:t1:5").await;
        assert_eq!(sent["runs"][4]["status"], "completed");
    }

    #[tokio::test]
    async fn only_an_idle_codex_conversation_takes_a_call() {
        let db = TempDb::new("voice-refusals");
        let (engine, codex, _) = codex(&db).await;
        let refusal = async |thread: &str| {
            let mut refused = call(&engine, 1, "c", thread, "one");
            heard(&mut refused).await.unwrap_err()
        };
        assert_eq!(refusal("nope").await, VoiceCallRefusal::ThreadNotFound);
        dispatch(&engine, create("claude", "create-claude")).await;
        assert_eq!(
            refusal("claude").await,
            VoiceCallRefusal::Unsupported("Voice calls need a Codex thread.")
        );
        let mut empty = create("empty", "create-empty");
        empty["modelSelection"] = json!({"instanceId": "codex", "model": "m"});
        dispatch(&engine, empty).await;
        assert!(matches!(
            refusal("empty").await,
            VoiceCallRefusal::Unsupported(_)
        ));
        dispatch(&engine, message("t1", "goal", "goal")).await;
        let view = run_to_end(&engine, "t1", "run:t1:2").await;
        assert_eq!(view["providerThreads"][0]["goal"]["status"], "active");
        assert_eq!(refusal("t1").await, VoiceCallRefusal::Busy);
        assert_eq!(said(&codex, "call native-1"), 0);
    }

    async fn free(engine: &SqliteEngine) {
        timeout(Duration::from_secs(5), async {
            while engine.inner().voice_calls.holds("t1") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the thread is free");
    }

    /// Once the owner gave up, before the admission or while the thread still loads, its offer
    /// goes nowhere and the thread is free for the next call.
    #[tokio::test]
    async fn an_owner_that_gave_up_starts_nothing() {
        let db = TempDb::new("voice-gave-up");
        let (engine, codex, clock) = codex(&db).await;
        drop(call(&engine, 1, "left", "t1", "one"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        free(&engine).await;
        assert_eq!(said(&codex, "call native-1"), 0, "left before admission");

        // While its session opens, or while the thread loads in it.
        let cases = [
            ("open", false),
            ("open", true),
            ("resume", false),
            ("resume", true),
        ];
        for (n, (slow, leaves)) in cases.into_iter().enumerate() {
            let case = format!("{slow}, leaves: {leaves}");
            clock.advance(Duration::from_secs(3600));
            engine.release_idle_sessions().await;
            assert_eq!(engine.inner().live_count(), 0);
            let (entered, loading) = tokio::sync::oneshot::channel();
            let (release, held) = tokio::sync::oneshot::channel();
            let gate = match slow {
                "open" => &codex.open_session_gate,
                _ => &codex.resume_gate,
            };
            *crate::lock(gate) = Some((entered, held));
            let mut starting = call(&engine, 1, "c", "t1", "one");
            timeout(Duration::from_secs(5), loading)
                .await
                .expect("the thread loads")
                .unwrap();
            if leaves {
                drop(starting);
            } else {
                engine.stop_voice_call(1, "t1", "c").unwrap();
                assert_eq!(ended(&mut starting).await, CallEnd::Stopped, "{case}");
            }
            // The thread takes text before the slow load is over. Its turn waits for the load,
            // so the two never use the session side by side.
            free(&engine).await;
            let prompts = crate::lock(&codex.prompts).len();
            let sessions = count(&codex.sessions);
            dispatch(&engine, message("t1", &format!("text{n}"), "meanwhile")).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(crate::lock(&codex.prompts).len(), prompts, "{case}");
            assert_eq!(count(&codex.sessions), sessions, "{case}");
            release.send(()).unwrap();
            let view = run_to_end(&engine, "t1", &format!("run:t1:{}", n + 2)).await;
            assert_eq!(view["runs"][n + 1]["status"], "completed", "{case}");
            assert_eq!(said(&codex, "call native-1"), n, "{case}");

            let mut next = settled_call(&engine).await;
            engine.stop_voice_call(2, "t1", "c").unwrap();
            assert_eq!(ended(&mut next).await, CallEnd::Stopped);
        }
        // Nothing of the given up calls keeps the session from the idle reaper.
        clock.advance(Duration::from_secs(3600));
        engine.release_idle_sessions().await;
        assert_eq!(engine.inner().live_count(), 0);
    }

    async fn until(what: &str, holds: impl Fn() -> bool) {
        timeout(Duration::from_secs(5), async {
            while !holds() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// One load is slow, and its owner redials and gives up again and again. Only that load
    /// goes on: no given up call leaves a waiter, a task or its offer behind.
    #[tokio::test]
    async fn given_up_redials_leave_nothing_behind_a_slow_load() {
        use conn_provider::testing::sdp_holders;
        let db = TempDb::new("voice-redials");
        let (engine, codex, clock) = codex(&db).await;
        let offer = Sdp::new(format!("v=0\r\na=ice-pwd:{SECRET}\r\n"));
        let redial = || {
            engine.start_voice_call(StartVoiceCall {
                owner: 1,
                call_id: "c".into(),
                thread_id: "t1".into(),
                offer: offer.clone(),
            })
        };
        let loads = || engine.inner().voice_loads.users("t1");
        let tasks = || {
            tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks()
        };
        for (n, slow) in ["open", "resume"].into_iter().enumerate() {
            clock.advance(Duration::from_secs(3600));
            engine.release_idle_sessions().await;
            assert_eq!(engine.inner().live_count(), 0);
            let (entered, loading) = tokio::sync::oneshot::channel();
            let (release, held) = tokio::sync::oneshot::channel();
            let gate = match slow {
                "open" => &codex.open_session_gate,
                _ => &codex.resume_gate,
            };
            *crate::lock(gate) = Some((entered, held));
            let mut first = redial();
            timeout(Duration::from_secs(5), loading)
                .await
                .expect("the first call loads")
                .unwrap();
            engine.stop_voice_call(1, "t1", "c").unwrap();
            assert_eq!(ended(&mut first).await, CallEnd::Stopped);
            drop(first);
            until("the load holds no offer", || sdp_holders(&offer) == 1).await;
            assert_eq!(loads(), 1, "{slow}: only the load goes on");
            let settled = tasks();

            for i in 0..20 {
                let mut again = redial();
                // Admitted, and waiting for the load.
                until("the redial waits for the load", || loads() == 2).await;
                assert!(engine.inner().voice_calls.holds("t1"));
                if i % 2 == 0 {
                    engine.stop_voice_call(1, "t1", "c").unwrap();
                    assert_eq!(ended(&mut again).await, CallEnd::Stopped);
                }
                drop(again);
                free(&engine).await;
                let left = format!("{slow}: redial {i} leaves something behind");
                until(&left, || {
                    loads() == 1 && sdp_holders(&offer) == 1 && tasks() == settled
                })
                .await;
            }

            // The thread takes text, whose turn waits for the load.
            let prompts = crate::lock(&codex.prompts).len();
            dispatch(&engine, message("t1", &format!("text-{slow}"), "meanwhile")).await;
            until("the turn waits for the load", || loads() == 2).await;
            assert_eq!(crate::lock(&codex.prompts).len(), prompts);
            release.send(()).unwrap();
            let view = run_to_end(&engine, "t1", &format!("run:t1:{}", n + 2)).await;
            assert_eq!(view["runs"][n + 1]["status"], "completed");
            assert_eq!(
                said(&codex, "call native-1"),
                n,
                "no given up offer went out"
            );
            until("the lock is gone", || loads() == 0).await;
            let mut next = settled_call(&engine).await;
            engine.stop_voice_call(2, "t1", "c").unwrap();
            assert_eq!(ended(&mut next).await, CallEnd::Stopped);
        }
        clock.advance(Duration::from_secs(3600));
        engine.release_idle_sessions().await;
        assert_eq!(engine.inner().live_count(), 0);
    }

    /// The same while the store is busy: a call given up before it is admitted lets go of its
    /// offer at once, and of the thread as soon as the store answers.
    #[tokio::test]
    async fn a_call_given_up_at_a_busy_store_keeps_no_offer() {
        use conn_provider::testing::sdp_holders;
        let db = TempDb::new("voice-busy-store");
        let (engine, codex, _) = codex(&db).await;
        let (busy, is_busy) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let inner = engine.inner().clone();
        let store = tokio::spawn(async move {
            inner
                .db(move |_| {
                    let _ = busy.send(());
                    let _ = released.recv();
                })
                .await;
        });
        is_busy.await.unwrap();
        let offer = Sdp::new(format!("v=0\r\na=ice-pwd:{SECRET}\r\n"));
        let mut calls = Vec::new();
        for i in 0..6 {
            calls.push(engine.start_voice_call(StartVoiceCall {
                owner: 1,
                call_id: format!("c{i}"),
                thread_id: "t1".into(),
                offer: offer.clone(),
            }));
        }
        // Past their first check of the owner, into the wait for the store.
        tokio::time::sleep(Duration::from_millis(20)).await;
        for i in 0..3 {
            engine.stop_voice_call(1, "t1", &format!("c{i}")).unwrap();
        }
        calls.truncate(3);
        let kept = timeout(Duration::from_secs(1), async {
            while sdp_holders(&offer) > 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        release.send(()).unwrap();
        store.await.unwrap();
        kept.expect("given up calls keep no offer");
        for call in &mut calls {
            assert_eq!(ended(call).await, CallEnd::Stopped);
        }
        free(&engine).await;
        assert_eq!(said(&codex, "call native-1"), 0);
        let mut next = settled_call(&engine).await;
        engine.stop_voice_call(2, "t1", "c").unwrap();
        assert_eq!(ended(&mut next).await, CallEnd::Stopped);
    }

    /// A thread archived while its session still opens for a call keeps neither.
    #[tokio::test]
    async fn an_archive_ends_a_call_that_still_loads() {
        let db = TempDb::new("voice-archived-loading");
        let (engine, codex, clock) = codex(&db).await;
        for leaves in [false, true] {
            clock.advance(Duration::from_secs(3600));
            engine.release_idle_sessions().await;
            let (entered, loading) = tokio::sync::oneshot::channel();
            let (release, held) = tokio::sync::oneshot::channel();
            *crate::lock(&codex.open_session_gate) = Some((entered, held));
            let mut starting = call(&engine, 1, "c", "t1", "one");
            timeout(Duration::from_secs(5), loading)
                .await
                .expect("the session opens")
                .unwrap();
            if leaves {
                engine.stop_voice_call(1, "t1", "c").unwrap();
                assert_eq!(ended(&mut starting).await, CallEnd::Stopped);
            }
            let change = |kind: &str| json!({"type": kind, "commandId": format!("{kind}{leaves}"), "threadId": "t1"});
            dispatch(&engine, change("thread.archive")).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            release.send(()).unwrap();
            timeout(Duration::from_secs(5), async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                while engine.inner().live_count() > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("no session stays on an archived thread");
            if !leaves {
                let refused = heard(&mut starting).await;
                assert_eq!(refused, Err(VoiceCallRefusal::Failed));
            }
            free(&engine).await;
            assert_eq!(said(&codex, "call native-1"), 0);
            dispatch(&engine, change("thread.unarchive")).await;
        }
    }

    /// A call right after a turn. Whatever of the turn still settles, it is not refused.
    async fn settled_call(engine: &SqliteEngine) -> Call {
        let mut next = call(engine, 2, "c", "t1", "two");
        answered(&mut next).await;
        next
    }

    /// Holds the next `provider-turn.start` right before its row settles, runs a turn to its end
    /// and returns what lets that row settle.
    async fn ended_before_its_start_settled(
        engine: &SqliteEngine,
        run: u32,
    ) -> tokio::sync::oneshot::Sender<()> {
        let (entered, settling) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        crate::lock(&engine.inner().worker_hooks).settle_pause =
            Some(("provider-turn.start", entered, held));
        let text = format!("text {run}");
        dispatch(engine, message("t1", &text, &text)).await;
        timeout(Duration::from_secs(5), settling)
            .await
            .expect("the start returns")
            .unwrap();
        let view = run_to_end(engine, "t1", &format!("run:t1:{run}")).await;
        assert_eq!(view["runs"][run as usize - 1]["status"], "completed");
        release
    }

    /// The call neither starts nor is refused.
    async fn waits(call: &mut Call) {
        let early = timeout(Duration::from_millis(100), call.recv()).await;
        assert!(early.is_err(), "the call waits: {early:?}");
    }

    /// A run shows its end before the outbox row that started it settles. The thread is idle by
    /// then, so a call waits for that row and is not refused as busy. Its owner can still leave.
    #[tokio::test]
    async fn a_call_waits_for_the_start_of_a_turn_that_ended() {
        let db = TempDb::new("voice-start-settles");
        let (engine, codex, _) = codex(&db).await;
        let release = ended_before_its_start_settled(&engine, 2).await;

        let mut left = call(&engine, 1, "left", "t1", "one");
        waits(&mut left).await;
        engine.stop_voice_call(1, "t1", "left").unwrap();
        assert_eq!(ended(&mut left).await, CallEnd::Stopped);
        assert_eq!(said(&codex, "call native-1"), 0, "Codex never hears it");

        let mut next = call(&engine, 1, "c", "t1", "two");
        waits(&mut next).await;
        assert!(!engine.inner().voice_calls.holds("t1"), "text may go first");
        release.send(()).unwrap();
        answered(&mut next).await;
        assert_eq!(said(&codex, "call native-1"), 1);
        // Work that goes on still refuses a call at once.
        let mut other = call(&engine, 2, "c", "t1", "three");
        assert_eq!(heard(&mut other).await, Err(VoiceCallRefusal::Busy));
    }

    /// Text that comes while a call waits goes first, and refuses the call.
    #[tokio::test]
    async fn text_goes_before_a_call_that_waits_for_an_ended_turn() {
        let db = TempDb::new("voice-start-settles-text");
        let (engine, codex, _) = codex(&db).await;
        let release = ended_before_its_start_settled(&engine, 2).await;
        let mut late = call(&engine, 1, "c", "t1", "one");
        waits(&mut late).await;
        dispatch(&engine, message("t1", "hang", "hang")).await;
        release.send(()).unwrap();
        assert_eq!(heard(&mut late).await, Err(VoiceCallRefusal::Busy));
        assert_eq!(said(&codex, "call native-1"), 0);
    }

    /// A shutdown may leave the row for the next process, so a call does not wait for it then.
    #[tokio::test]
    async fn a_shutdown_ends_the_wait_for_an_ended_turn() {
        let db = TempDb::new("voice-start-settles-shutdown");
        let (engine, codex, _) = codex(&db).await;
        let _release = ended_before_its_start_settled(&engine, 2).await;
        let mut waiting = call(&engine, 1, "c", "t1", "one");
        waits(&mut waiting).await;
        engine.begin_shutdown();
        assert_eq!(heard(&mut waiting).await, Err(VoiceCallRefusal::Failed));
        let mut later = call(&engine, 1, "d", "t1", "two");
        assert_eq!(heard(&mut later).await, Err(VoiceCallRefusal::Failed));
        assert_eq!(said(&codex, "call native-1"), 0);
    }

    /// A rollback settles its own row, and that wakes a waiting call too.
    #[tokio::test]
    async fn a_call_waits_for_a_rollback_under_way() {
        let db = TempDb::new("voice-rollback");
        let repo = super::super::checkpoint_tests::Repo::new("voice-rollback");
        let (engine, codex, _) = codex_in(&db, &repo.root(), true).await;
        dispatch(&engine, message("t1", "second", "second")).await;
        run_to_end(&engine, "t1", "run:t1:2").await;
        let view = projection(&engine, "t1").await;
        let checkpoints = view["checkpoints"].as_array().unwrap();
        let first = checkpoints
            .iter()
            .find(|checkpoint| checkpoint["ordinalWithinScope"] == 1)
            .expect("a checkpoint of the first run");
        let (entered, starting) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        crate::lock(&engine.inner().worker_hooks).run_pause =
            Some(("provider-thread.rollback", entered, held));
        dispatch(
            &engine,
            json!({
                "type": "checkpoint.rollback", "commandId": "rollback", "threadId": "t1",
                "scopeId": first["scopeId"], "checkpointId": first["id"], "restoreFiles": false,
            }),
        )
        .await;
        timeout(Duration::from_secs(5), starting)
            .await
            .expect("the rollback begins")
            .unwrap();
        let mut next = call(&engine, 1, "c", "t1", "one");
        waits(&mut next).await;
        assert_eq!(said(&codex, "call native-1"), 0);
        release.send(()).unwrap();
        answered(&mut next).await;
        let view = projection(&engine, "t1").await;
        assert_eq!(view["runs"][1]["status"], "rolled_back");
    }

    /// An answer to an async question is a message from the user, so a call keeps it out like
    /// a typed one. Dismissing the question sends nothing and goes through.
    #[tokio::test]
    async fn an_async_answer_waits_for_the_call_like_a_typed_message() {
        let db = TempDb::new("voice-async-answer");
        let (engine, codex, _) = codex(&db).await;
        seed_async_question(&engine).await;
        let mut held = call(&engine, 1, "c", "t1", "one");
        answered(&mut held).await;
        let before = projection(&engine, "t1").await;

        in_call(&engine, async_answer("answer")).await;
        assert_eq!(projection(&engine, "t1").await, before);
        assert_eq!(before["runtimeRequests"][0]["status"], "pending");
        assert!(!engine.has_receipt("answer").await.unwrap());

        engine.stop_voice_call(1, "t1", "c").unwrap();
        assert_eq!(ended(&mut held).await, CallEnd::Stopped);
        dispatch(&engine, async_answer("answer")).await;
        let after = run_to_end(&engine, "t1", "run:t1:2").await;
        assert_eq!(after["runtimeRequests"][0]["status"], "resolved");
        // The same command again is the same answer, also in the next call.
        let mut next = call(&engine, 1, "d", "t1", "two");
        answered(&mut next).await;
        dispatch(&engine, async_answer("answer")).await;
        let after = projection(&engine, "t1").await;
        assert_eq!(after["runs"].as_array().unwrap().len(), 2);
        assert_eq!(crate::lock(&codex.prompts).len(), 2);

        seed_async_question(&engine).await;
        let mut dismiss = async_answer("dismiss");
        dismiss["decision"] = json!("cancel");
        dispatch(&engine, dismiss).await;
        let dismissed = projection(&engine, "t1").await;
        assert_eq!(dismissed["runtimeRequests"][0]["status"], "resolved");
        assert_eq!(dismissed["runs"].as_array().unwrap().len(), 2);
        engine.stop_voice_call(1, "t1", "d").unwrap();
        assert_eq!(ended(&mut next).await, CallEnd::Stopped);
    }

    /// What someone says in the call, as the provider's session reports it.
    fn said_aloud(id: &str, role: &str, text: &str) -> ProviderEvent {
        let (user, at) = (role == "user", "2027-01-15T08:00:00.000Z");
        let kind = if user {
            "user_message"
        } else {
            "assistant_message"
        };
        let author = if user { "user" } else { "agent" };
        let mut item = json!({
            "id": format!("turn-item:speech:{id}"), "threadId": "t1", "runId": null,
            "nodeId": null, "providerThreadId": null, "providerTurnId": null,
            "nativeItemRef": null, "parentItemId": null, "ordinal": 0, "status": "completed",
            "title": null, "startedAt": at, "completedAt": at, "updatedAt": at, "type": kind,
            "messageId": format!("message:speech:{id}"), "text": text, "attachments": [],
            "createdBy": author, "creationSource": "provider",
        });
        if user {
            item["inputIntent"] = json!("turn_start");
        } else {
            item["streaming"] = json!(false);
        }
        from_json(json!({"type": "speech", "turnItem": item, "message": {
            "id": format!("message:speech:{id}"), "threadId": "t1", "runId": null, "nodeId": null,
            "role": role, "text": text, "attachments": [], "streaming": false,
            "createdAt": at, "updatedAt": at, "createdBy": author, "creationSource": "provider",
        }}))
        .unwrap()
    }

    /// The provider started `turn` on its own for what was said.
    fn started_itself(turn: &str) -> ProviderEvent {
        from_json(json!({"type": "continuation.requested", "threadId": "t1",
            "providerThreadId": "provider-thread:codex:t1", "detail": null, "voiceTurn": turn}))
        .unwrap()
    }

    async fn hang_up(engine: &SqliteEngine, held: &mut Call) {
        engine.stop_voice_call(1, "t1", "c").unwrap();
        assert_eq!(ended(held).await, CallEnd::Stopped);
    }

    /// Waits until run `n` (from 0) shows `status`, and its provider turn with `running`.
    async fn shows(engine: &SqliteEngine, n: usize, status: &str) -> Value {
        for _ in 0..500 {
            let view = projection(engine, "t1").await;
            let turns = view["providerTurns"].as_array().unwrap();
            let run = &view["runs"][n];
            if run["status"] == status
                && (status != "running" || turns.iter().any(|t| t["nodeId"] == run["rootNodeId"]))
            {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "run {n} never shows {status}: {}",
            projection(engine, "t1").await["runs"]
        );
    }

    fn texts(view: &Value) -> Vec<String> {
        let rows = view["visibleTurnItems"].as_array().unwrap();
        rows.iter()
            .map(|row| {
                let item = &row["item"];
                let text = item["text"].as_str().or(item["summary"].as_str());
                text.or(item["toolName"].as_str()).unwrap_or("-").to_owned()
            })
            .collect()
    }

    /// A spoken request runs while the call goes on: one run for the turn that works already, however
    /// often it is reported, with no prompt. What was said stands once. It outlives the hang-up,
    /// then what queued behind the call runs, then typed text.
    #[tokio::test]
    async fn realtime_handoff_once_runs_beside_the_call() {
        let db = TempDb::new("voice-handoff");
        let (engine, codex, _) = codex(&db).await;
        let mut held = call(&engine, 1, "c", "t1", "one");
        answered(&mut held).await;
        let (prompts, resumes) = (
            crate::lock(&codex.prompts).len(),
            crate::lock(&codex.resumes).len(),
        );
        // Another model for the next text must not load the thread again under the turn.
        dispatch(
            &engine,
            json!({"type": "thread.metadata.update", "commandId": "model", "threadId": "t1",
                "modelSelection": {"instanceId": "codex", "model": "other"}}),
        )
        .await;
        let mut wake = message("t1", "wake", "from an agent");
        wake["createdBy"] = json!("agent");
        wake["creationSource"] = json!("mcp");
        dispatch(&engine, wake).await;
        codex
            .speak([
                said_aloud("s1", "user", "Show the project."),
                started_itself("hang-1"),
                said_aloud("s1", "user", "Show the project."),
                started_itself("hang-1"),
                said_aloud("s2", "assistant", "On it."),
            ])
            .await;
        let during = shows(&engine, 2, "running").await;
        assert_eq!(during["runs"][1]["status"], "queued", "the agent waits");
        assert_eq!(during["runs"].as_array().unwrap().len(), 3);
        in_call(&engine, message("t1", "during", "during")).await;
        let mut second = call(&engine, 2, "d", "t1", "two");
        assert_eq!(heard(&mut second).await, Err(VoiceCallRefusal::Busy));

        hang_up(&engine, &mut held).await;
        let after = projection(&engine, "t1").await;
        assert_eq!(after["runs"][2]["status"], "running", "it goes on");
        assert_eq!(after["runs"][1]["status"], "queued");
        let mut early = call(&engine, 2, "d", "t1", "two");
        assert_eq!(heard(&mut early).await, Err(VoiceCallRefusal::Busy));

        codex.finish_background.notify_one();
        let done = run_to_end(&engine, "t1", "run:t1:2").await;
        assert_eq!(done["runs"][2]["status"], "completed");
        assert_eq!(done["runs"][1]["status"], "completed");
        assert_eq!(said(&codex, "take hang-1"), 1);
        assert_eq!(said(&codex, "start run:t1:3"), 0, "no turn was started");
        assert_eq!(said(&codex, "refuse hang-1"), 0);
        assert_eq!(
            crate::lock(&codex.prompts).len(),
            prompts + 1,
            "the agent's"
        );
        let resumed = crate::lock(&codex.resumes).len();
        assert!(resumed <= resumes + 1, "only the agent's text loads it");
        dispatch(&engine, message("t1", "typed", "typed")).await;
        let last = run_to_end(&engine, "t1", "run:t1:4").await;
        assert_eq!(last["runs"][3]["status"], "completed");
        let shown = texts(&last);
        for once in [
            "Show the project.",
            "On it.",
            "Spoken request",
            "orbit.project-show",
            "It is synthetic.",
            "typed",
        ] {
            let times = shown.iter().filter(|text| *text == once).count();
            assert_eq!(times, 1, "{once} in {shown:?}");
        }
        let at = |text: &str| shown.iter().position(|shown| shown == text).unwrap();
        assert!(at("Show the project.") < at("Spoken request"));
        assert!(at("Spoken request") < at("It is synthetic."));
        // The next call knows the answer and what was said, and no notice.
        let inner = engine.inner();
        let seeds = inner
            .db(|store| {
                let tx = store.tx()?;
                let seeds = crate::runner::voice_call::recent_messages(&tx, "t1");
                tx.rollback();
                seeds
            })
            .await
            .unwrap();
        let seeds: Vec<_> = seeds.into_iter().map(|seed| seed.text).collect();
        assert!(seeds.contains(&"It is synthetic.".to_owned()));
        assert!(!seeds.contains(&"Spoken request".to_owned()));
    }

    /// Two messages that Stop held, `run:t1:3` (A) and `run:t1:4` (B), and a call.
    async fn two_held(engine: &SqliteEngine) -> Call {
        dispatch(engine, message("t1", "hang", "hang")).await;
        for text in ["A", "B"] {
            let later = json!({"type": "queue_after_active"});
            dispatch(engine, message_with("t1", text, text, later, None)).await;
        }
        dispatch(
            engine,
            json!({"type": "thread.stop", "commandId": "stop", "threadId": "t1"}),
        )
        .await;
        run_to_end(engine, "t1", "run:t1:2").await;
        let mut held = call(engine, 1, "c", "t1", "one");
        answered(&mut held).await;
        held
    }

    fn send_now(command: &str, run: u32) -> Value {
        json!({"type": "queued-run.start", "commandId": command, "threadId": "t1",
            "runId": format!("run:t1:{run}")})
    }

    fn queue_of(view: &Value) -> Vec<Value> {
        let run = |n: usize| {
            let run = &view["runs"][n];
            json!([run["status"], run["queueHeld"]])
        };
        let position = |n: usize| view["runs"][n]["queuePosition"].as_u64();
        assert!(position(2) < position(3), "A stays before B");
        vec![run(2), run(3)]
    }

    /// After the hang-up an accepted voice turn still waits for its start. A held message sent now
    /// is refused as busy, with every hold as it was and no receipt. The same command sends that very
    /// message next once the turn is through.
    #[tokio::test]
    async fn realtime_handoff_once_keeps_the_selected_message_next() {
        let db = TempDb::new("voice-handoff-queue");
        let (engine, codex, _) = codex(&db).await;
        let mut held = two_held(&engine).await;
        let before = queue_of(&projection(&engine, "t1").await);
        assert_eq!(before[0][1], json!(true));
        assert_eq!(before[1][1], json!(true));
        let (entered, starting) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        *crate::lock(&codex.start_turn_gate) = Some((entered, gate));
        codex.speak([started_itself("hang-1")]).await;
        timeout(Duration::from_secs(5), starting)
            .await
            .expect("the run takes the turn during the call")
            .unwrap();
        hang_up(&engine, &mut held).await;

        let resume = json!({"type": "queue.resume", "commandId": "resume", "threadId": "t1"});
        for (command, id) in [(send_now("b", 4), "b"), (resume, "resume")] {
            in_call(&engine, command).await;
            assert!(!engine.has_receipt(id).await.unwrap(), "{id}");
            assert_eq!(queue_of(&projection(&engine, "t1").await), before, "{id}");
        }
        let prompts = crate::lock(&codex.prompts).len();

        release.send(()).unwrap();
        shows(&engine, 4, "running").await;
        codex.finish_background.notify_one();
        let done = run_to_end(&engine, "t1", "run:t1:5").await;
        assert_eq!(done["runs"][4]["status"], "completed");
        assert_eq!(queue_of(&done), before, "the queue waits for its person");
        assert_eq!(crate::lock(&codex.prompts).len(), prompts);

        dispatch(&engine, send_now("b", 4)).await;
        run_to_end(&engine, "t1", "run:t1:4").await;
        assert_eq!(crate::lock(&codex.prompts)[prompts], "B");
    }

    /// The next voice turn waits behind the one before: it is asked for with that turn's end, and
    /// goes before every queued message. It is not to be cancelled, held or overtaken there.
    #[tokio::test]
    async fn realtime_handoff_once_puts_the_next_request_first() {
        let db = TempDb::new("voice-handoff-next");
        let (engine, codex, _) = codex(&db).await;
        let mut held = two_held(&engine).await;
        let before = queue_of(&projection(&engine, "t1").await);
        codex.speak([started_itself("hang-1")]).await;
        shows(&engine, 4, "running").await;
        codex
            .speak([started_itself("v2"), started_itself("v3")])
            .await;
        shows(&engine, 6, "queued").await;
        hang_up(&engine, &mut held).await;
        in_call(&engine, send_now("b", 4)).await;
        for command in [
            json!({"type": "queued-run.cancel", "commandId": "cancel", "threadId": "t1", "runId": "run:t1:6"}),
            json!({"type": "run.interrupt", "commandId": "drop", "threadId": "t1", "runId": "run:t1:6"}),
        ] {
            assert!(engine.dispatch(from_json(command).unwrap()).await.is_err());
        }
        codex.finish_background.notify_one();
        let done = run_to_end(&engine, "t1", "run:t1:7").await;
        for run in [4, 5, 6] {
            assert_eq!(done["runs"][run]["status"], "completed", "{run}");
        }
        let takes: Vec<_> = crate::lock(&codex.calls)
            .iter()
            .filter(|call| call.starts_with("take"))
            .cloned()
            .collect();
        assert_eq!(takes, ["take hang-1", "take v2", "take v3"]);
        assert_eq!(queue_of(&done), before);
    }

    /// A turn that is gone, was stopped before its run took it, or has no thread to run on, ends
    /// there. The provider is told to stop it, no text is sent in its place, and the thread goes on.
    #[tokio::test]
    async fn realtime_handoff_once_leaves_no_stuck_run() {
        let db = TempDb::new("voice-handoff-stuck");
        let (engine, codex, _) = codex(&db).await;
        let mut held = call(&engine, 1, "c", "t1", "one");
        answered(&mut held).await;
        let prompts = crate::lock(&codex.prompts).len();
        codex.speak([started_itself("gone-1")]).await;
        let failed = shows(&engine, 1, "failed").await;
        let shown = failed["visibleTurnItems"].to_string();
        assert!(shown.contains("Codex no longer runs the spoken request."));
        assert_eq!(said(&codex, "refuse gone-1"), 1);

        let (entered, starting) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        *crate::lock(&codex.start_turn_gate) = Some((entered, gate));
        codex.speak([started_itself("gone-2")]).await;
        timeout(Duration::from_secs(5), starting)
            .await
            .unwrap()
            .unwrap();
        dispatch(
            &engine,
            json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:3"}),
        )
        .await;
        until("the provider hears of the Stop", || {
            said(&codex, "refuse gone-2") > 0
        })
        .await;
        release.send(()).unwrap();
        shows(&engine, 2, "interrupted").await;

        assert_eq!(crate::lock(&codex.prompts).len(), prompts);
        hang_up(&engine, &mut held).await;

        // A settled thread runs what a person says, as it runs what they type.
        dispatch(
            &engine,
            json!({"type": "thread.settle", "commandId": "settle", "threadId": "t1"}),
        )
        .await;
        let mut again = settled_call(&engine).await;
        codex.speak([started_itself("v3")]).await;
        shows(&engine, 3, "completed").await;
        assert_eq!(crate::lock(&codex.prompts).len(), prompts);
        engine.stop_voice_call(2, "t1", "c").unwrap();
        assert_eq!(ended(&mut again).await, CallEnd::Stopped);
        dispatch(&engine, message("t1", "typed", "typed")).await;
        let last = run_to_end(&engine, "t1", "run:t1:5").await;
        assert_eq!(last["runs"][4]["status"], "completed");
    }

    /// On a settled thread the end of a run closes the session. A request that Codex took meanwhile
    /// works in that very session, so the close waits for it: past the hang-up, and also while the
    /// first run still waits for a busy checkout.
    #[tokio::test]
    async fn realtime_handoff_once_keeps_the_session_for_the_next_request() {
        use std::sync::atomic::Ordering::SeqCst;
        for busy in [false, true] {
            let db = TempDb::new("voice-handoff-settled");
            let repo = super::super::checkpoint_tests::Repo::new("voice-handoff-settled");
            let (engine, codex, _) = codex_in(&db, &repo.root(), busy).await;
            let settle =
                |id: &str| json!({"type": "thread.settle", "commandId": id, "threadId": "t1"});
            dispatch(&engine, settle("settle")).await;
            let mut held = settled_call(&engine).await;
            let (opened, closed) = (codex.sessions.load(SeqCst), codex.closed.load(SeqCst));
            codex.speak([started_itself("hang-1")]).await;
            shows(&engine, 1, "running").await;
            let locks = engine.inner().checkpoints.clone();
            let lease = if let Some(locks) = &locks {
                let lease = locks.workspace(&repo.root()).await;
                codex.finish_background.notify_one();
                shows(&engine, 1, "waiting").await;
                Some(lease)
            } else {
                None
            };
            codex.speak([started_itself("hang-2")]).await;
            shows(&engine, 2, "queued").await;
            engine.stop_voice_call(2, "t1", "c").unwrap();
            assert_eq!(ended(&mut held).await, CallEnd::Stopped);

            match lease {
                Some(lease) => drop(lease),
                None => codex.finish_background.notify_one(),
            }
            let view = shows(&engine, 2, "running").await;
            assert_eq!(view["runs"][1]["status"], "completed", "{busy}");
            assert_eq!(codex.closed.load(SeqCst), closed, "{busy}");
            codex.finish_background.notify_one();
            shows(&engine, 2, "completed").await;
            assert_eq!(said(&codex, "take hang-1"), 1);
            assert_eq!(said(&codex, "take hang-2"), 1);
            assert_eq!(codex.sessions.load(SeqCst), opened, "one session");
            until("the session closes after the last one", || {
                codex.closed.load(SeqCst) == closed + 1
            })
            .await;
        }
    }

    /// The provider starts spoken requests with the mode that the call began with, so the mode stays
    /// as it is until the call ends.
    #[tokio::test]
    async fn realtime_handoff_once_keeps_the_mode_of_the_call() {
        let db = TempDb::new("voice-handoff-mode");
        let (engine, _codex, _) = codex(&db).await;
        let mut held = call(&engine, 1, "c", "t1", "one");
        answered(&mut held).await;
        let before = projection(&engine, "t1").await["thread"].clone();
        let runtime = json!({"type": "thread.runtime-mode.set", "commandId": "mode",
            "threadId": "t1", "runtimeMode": "approval-required"});
        let plan = json!({"type": "thread.interaction-mode.set", "commandId": "plan",
            "threadId": "t1", "interactionMode": "plan"});
        in_call(&engine, runtime.clone()).await;
        in_call(&engine, plan.clone()).await;
        assert_eq!(projection(&engine, "t1").await["thread"], before);
        hang_up(&engine, &mut held).await;
        dispatch(&engine, runtime).await;
        dispatch(&engine, plan).await;
        let after = projection(&engine, "t1").await["thread"].clone();
        assert_eq!(after["runtimeMode"], "approval-required");
        assert_eq!(after["interactionMode"], "plan");
    }

    /// The engine queued a run for a voice turn that then became a text's. That run is taken back
    /// before anything starts it: nothing fails, shows or holds the queue. Another turn's run stays.
    #[tokio::test]
    async fn realtime_handoff_once_takes_back_a_run_whose_turn_is_a_texts() {
        let db = TempDb::new("voice-handoff-taken");
        let (engine, codex, _) = codex(&db).await;
        dispatch(&engine, message("t1", "text", "hang")).await;
        shows(&engine, 1, "running").await;
        let later = json!({"type": "queue_after_active"});
        dispatch(&engine, message_with("t1", "next", "next", later, None)).await;
        let taken = |turn: &str| -> ProviderEvent {
            from_json(json!({"type": "voice_turn.taken", "threadId": "t1", "voiceTurn": turn}))
                .unwrap()
        };
        codex
            .speak([started_itself("v1"), started_itself("v2"), taken("v1")])
            .await;
        let view = shows(&engine, 3, "cancelled").await;
        assert_eq!(view["runs"][4]["status"], "queued");
        dispatch(
            &engine,
            json!({"type": "run.interrupt", "commandId": "end", "threadId": "t1", "runId": "run:t1:2"}),
        )
        .await;
        let done = run_to_end(&engine, "t1", "run:t1:3").await;
        assert_eq!(done["runs"][2]["status"], "completed", "the queue goes on");
        assert_eq!(done["runs"][4]["status"], "completed");
        assert_eq!(said(&codex, "take v1"), 0);
        assert_eq!(said(&codex, "take v2"), 1);
        let notices = texts(&done);
        let notices = notices.iter().filter(|text| *text == "Spoken request");
        assert_eq!(notices.count(), 1, "only the one that ran");
        let items = done["turnItems"].as_array().unwrap();
        assert!(items.iter().all(|item| item["type"] != "error"));
    }

    /// A call loads its thread for what Codex may start on it.
    #[tokio::test]
    async fn realtime_handoff_once_loads_the_thread_for_the_call() {
        let db = TempDb::new("voice-handoff-load");
        let (engine, codex, clock) = codex(&db).await;
        clock.advance(Duration::from_secs(3600));
        engine.release_idle_sessions().await;
        assert_eq!(engine.inner().live_count(), 0);
        let mut held = call(&engine, 1, "c", "t1", "one");
        answered(&mut held).await;
        assert_eq!(said(&codex, "load native-1 for a call"), 1);
        hang_up(&engine, &mut held).await;
    }
}
