//! The Orbit tasks a thread owns: which change wins, and when a finished chain settles.

use conn_contract::ThreadOrbitTask;

use super::*;
use crate::{
    OrbitChainEnd, OrbitCompletion, OrbitSettleTarget, OrbitTaskChange, OrbitTaskSync,
    OrbitTasksSynced, OrbitWakeOutcome, orbit_wake_id,
};

const AT: &str = "2026-01-01T00:00:00Z";
const LATER: &str = "2100-01-01T00:00:00.000Z";

fn upsert(id: i64, stage: &str) -> OrbitTaskChange {
    let task: ThreadOrbitTask = from_json(json!({
        "taskId": id, "taskKey": format!("ACME-{id}"), "projectSlug": "acme", "title": "T",
        "stage": stage, "needsAttention": false, "updatedAt": AT,
    }))
    .unwrap();
    OrbitTaskChange::Upsert(Box::new(task))
}

fn change(id: i64, sequence: u64, at: &str, change: OrbitTaskChange) -> OrbitTaskSync {
    OrbitTaskSync {
        task_id: id,
        sequence,
        updated_at: at.into(),
        change,
        completes: None,
    }
}

/// The merge that finished task `id`'s chain, as event `key`.
fn merged(id: i64, sequence: u64, key: &str, wake: bool) -> OrbitTaskSync {
    OrbitTaskSync {
        completes: Some(OrbitChainEnd {
            event_key: key.into(),
            wake,
        }),
        ..change(id, sequence, AT, OrbitTaskChange::Ended)
    }
}

fn completion(id: i64, key: &str) -> OrbitCompletion {
    OrbitCompletion {
        thread_id: "t1".into(),
        task_id: id,
        event_key: key.into(),
    }
}

async fn apply(engine: &SqliteEngine, sync: OrbitTaskSync) -> OrbitTasksSynced {
    engine.sync_orbit_task("t1", sync).await.unwrap().unwrap()
}

async fn thread(engine: &SqliteEngine) -> Value {
    engine.get_thread_projection("t1".into()).await.unwrap()["thread"].clone()
}

async fn stage(engine: &SqliteEngine) -> Value {
    thread(engine).await["orbitTasks"][0]["stage"].clone()
}

async fn is_settled(engine: &SqliteEngine) -> bool {
    crate::is_settled(&thread(engine).await)
}

async fn on_thread(engine: &SqliteEngine, kind: &str, id: &str, extra: Value) {
    let mut command = json!({"type": kind, "commandId": id, "threadId": "t1"});
    command
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    dispatch(engine, command).await;
}

/// The wake of event `key`, as the route sends it.
fn wake(key: &str) -> conn_contract::Command {
    let id = orbit_wake_id("t1", 1, key);
    from_json(json!({
        "type": "message.dispatch", "commandId": id, "threadId": "t1", "messageId": id,
        "text": "The chain merged.", "attachments": [], "createdBy": "user",
        "creationSource": "server", "dispatchMode": {"type": "queue_after_active"},
    }))
    .unwrap()
}

/// Posts the wake of event `key` as part of delivery `sync`.
async fn post(
    engine: &SqliteEngine,
    sync: &OrbitTaskSync,
    key: &str,
) -> Result<OrbitWakeOutcome, EngineError<conn_contract::DispatchCommandError>> {
    engine.post_orbit_wake(wake(key), sync, key).await
}

async fn target(engine: &SqliteEngine, id: i64, key: &str) -> Option<OrbitSettleTarget> {
    let completion = completion(id, key);
    engine.orbit_settle_target(&completion).await.unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn only_a_change_that_advances_is_written_and_a_removed_task_stays_removed() {
    let db = TempDb::new("orbit-order");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    let nanos = |fraction: &str| format!("2026-01-01T00:00:00.{fraction}Z");

    apply(&engine, change(1, 5, &nanos("000000002"), upsert(1, "b"))).await;
    // An older sequence loses though its task is newer; so does one nanosecond less.
    apply(&engine, change(1, 4, LATER, upsert(1, "old"))).await;
    apply(&engine, change(1, 5, &nanos("000000001"), upsert(1, "old"))).await;
    // The same change again is a retry.
    apply(&engine, change(1, 5, &nanos("000000002"), upsert(1, "old"))).await;
    assert_eq!(stage(&engine).await, "b");
    // One nanosecond more wins, whatever the offset it is written in.
    let east = "2026-01-01T02:00:00.000000003+02:00";
    apply(&engine, change(1, 5, east, upsert(1, "c"))).await;
    assert_eq!(stage(&engine).await, "c");
    // At one version the end of the task wins over any other state.
    apply(&engine, change(1, 5, east, OrbitTaskChange::Ended)).await;
    let tie = apply(&engine, change(1, 5, east, upsert(1, "old"))).await;
    assert!(tie.superseded);
    assert!(thread(&engine).await.get("orbitTasks").is_none());

    // A removal of a task the thread never showed counts too, and all of it outlives a restart.
    apply(&engine, change(2, 7, AT, OrbitTaskChange::Unbound)).await;
    drop(engine);
    let (engine, _) = open(&db);
    for (id, sequence) in [(1, 4), (2, 6)] {
        let late = apply(&engine, change(id, sequence, LATER, upsert(id, "old"))).await;
        assert!(late.superseded, "{id}");
    }
    assert!(thread(&engine).await.get("orbitTasks").is_none());
    // The Hub gives the task back with a newer delivery.
    let back = apply(&engine, change(2, 8, AT, upsert(2, "todo"))).await;
    assert!(!back.superseded);
    assert_eq!(stage(&engine).await, "todo");
    let late = apply(&engine, change(2, 7, AT, OrbitTaskChange::Unbound)).await;
    assert!(late.superseded, "an old removal takes nothing away");
    assert_eq!(stage(&engine).await, "todo");

    for at in ["yesterday", "2026-01-01 00:00:00Z", "2026-02-30T00:00:00Z"] {
        let sync = change(3, 9, at, upsert(3, "todo"));
        assert!(engine.sync_orbit_task("t1", sync).await.is_err(), "{at}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_list_shows_100_tasks_but_every_owned_task_keeps_the_thread() {
    let db = TempDb::new("orbit-cap");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    for id in 1..=102 {
        let at = format!("2026-01-01T00:{:02}:{:02}Z", id / 60, id % 60);
        apply(&engine, change(id, 1, &at, upsert(id, "todo"))).await;
    }
    let shown = thread(&engine).await["orbitTasks"].clone();
    assert_eq!(shown.as_array().unwrap().len(), 100);
    assert_eq!(shown[0]["taskId"], 3, "the ones that changed last");
    for id in 3..=102 {
        apply(&engine, merged(id, 2, "m", false)).await;
        assert_eq!(target(&engine, id, "m").await, None, "{id}");
    }
    // The two that were never shown come up, and hold the thread against both settlements.
    let shown = thread(&engine).await["orbitTasks"].clone();
    assert_eq!(shown.as_array().unwrap().len(), 2);
    let auto = |id: &str| json!({"type": "thread.auto-settle", "commandId": id, "threadId": "t1", "snapshotAt": LATER});
    let refused = rejection(&engine, auto("a1")).await;
    assert!(refused.contains("still owns an Orbit task"), "{refused}");
    assert_eq!(engine.settlement_candidates(None).await.unwrap().len(), 0);

    apply(&engine, merged(1, 2, "m", false)).await;
    assert_eq!(target(&engine, 1, "m").await, None);
    apply(&engine, merged(2, 2, "m", false)).await;
    assert_eq!(target(&engine, 2, "m").await, Some(OrbitSettleTarget::Now));
    assert_eq!(engine.settlement_candidates(None).await.unwrap().len(), 1);
    dispatch(&engine, auto("a2")).await;
    assert!(is_settled(&engine).await);
}

/// Each change lands after the caller decided to settle: after the sweep's read, whose snapshot
/// still holds, and after the completion was recorded. Only an explicit settle still goes through.
#[tokio::test(flavor = "current_thread")]
async fn automatic_settles_recheck_a_pin_an_opt_out_and_a_new_task_in_their_own_write() {
    for case in ["pin", "opt-out", "task"] {
        let db = TempDb::new("orbit-recheck");
        let (engine, _) = open(&db);
        dispatch(&engine, create("t1", "c1")).await;
        apply(&engine, merged(1, 1, "idle", false)).await;
        assert_eq!(
            target(&engine, 1, "idle").await,
            Some(OrbitSettleTarget::Now)
        );
        assert!(apply(&engine, merged(2, 1, "wake", true)).await.settles);
        match case {
            "pin" => on_thread(&engine, "thread.pin", "pin", json!({})).await,
            "opt-out" => {
                let off = json!({"enabled": false});
                on_thread(&engine, "thread.auto-settle.set", "off", off).await;
            }
            _ => {
                apply(&engine, change(3, 1, AT, upsert(3, "todo"))).await;
            }
        }
        let auto = json!({"type": "thread.auto-settle", "commandId": "sweep", "threadId": "t1",
            "snapshotAt": LATER});
        assert!(!rejection(&engine, auto).await.is_empty(), "{case}");
        for (id, key) in [(1, "idle"), (2, "wake")] {
            let completion = completion(id, key);
            engine
                .settle_orbit_completion(&completion, None)
                .await
                .unwrap();
            assert!(!is_settled(&engine).await, "{case} {key}");
            assert_eq!(target(&engine, id, key).await, None, "{case}: it is over");
        }
        on_thread(&engine, "thread.settle", "mine", json!({})).await;
        assert!(is_settled(&engine).await, "{case}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_repeated_completion_never_settles_later_work() {
    let db = TempDb::new("orbit-repeat");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    let event = || merged(1, 1, "m", false);
    let done = completion(1, "m");
    assert!(apply(&engine, event()).await.settles);
    // The first attempt stopped before its settle, and the user went on.
    dispatch(&engine, message("t1", "later", "hello")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    assert!(apply(&engine, event()).await.settles);
    assert_eq!(target(&engine, 1, "m").await, Some(OrbitSettleTarget::Now));
    engine.settle_orbit_completion(&done, None).await.unwrap();
    assert!(!is_settled(&engine).await);
    assert!(!apply(&engine, event()).await.settles);

    // One that settled is over: the thread reopened, a repeat finds neither run.
    assert!(apply(&engine, merged(2, 1, "m", false)).await.settles);
    let done = completion(2, "m");
    engine.settle_orbit_completion(&done, None).await.unwrap();
    assert!(is_settled(&engine).await);
    on_thread(
        &engine,
        "thread.unsettle",
        "back",
        json!({"reason": "user"}),
    )
    .await;
    dispatch(&engine, message("t1", "more", "hang")).await;
    assert!(!apply(&engine, merged(2, 1, "m", false)).await.settles);
    assert_eq!(target(&engine, 2, "m").await, None);
    engine.settle_orbit_completion(&done, None).await.unwrap();
    assert!(!is_settled(&engine).await);

    // A turn that still runs at the event is its target, also after a later one starts.
    let event = || merged(3, 1, "m", false);
    let running = Some(OrbitSettleTarget::AfterRun("run:t1:2".into()));
    assert!(apply(&engine, event()).await.settles);
    assert_eq!(target(&engine, 3, "m").await, running);
    let mut queued = message("t1", "next", "hello");
    queued["dispatchMode"] = json!({"type": "queue_after_active"});
    dispatch(&engine, queued).await;
    apply(&engine, event()).await;
    assert_eq!(target(&engine, 3, "m").await, running);
}

/// The archive lands after the event was synced. The admission itself refuses the wake, records
/// nothing under its id, and later binds the run it starts to the completion in the same write.
#[tokio::test(flavor = "current_thread")]
async fn an_archived_thread_admits_no_wake_and_a_wake_binds_its_own_run() {
    let db = TempDb::new("orbit-archived");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    let event = merged(1, 1, "m", true);
    assert!(apply(&engine, event.clone()).await.settles);
    on_thread(&engine, "thread.archive", "away", json!({})).await;
    let Err(EngineError::Rejected(error)) = post(&engine, &event, "m").await else {
        panic!("an archived thread took the wake");
    };
    assert_eq!(
        to_json(&error)["cause"]["_tag"],
        crate::THREAD_ARCHIVED_ERROR
    );
    let projection = engine.get_thread_projection("t1".into()).await.unwrap();
    assert_eq!(projection["runs"], json!([]));
    assert_eq!(target(&engine, 1, "m").await, None);

    on_thread(&engine, "thread.unarchive", "back", json!({})).await;
    for outcome in [OrbitWakeOutcome::Posted, OrbitWakeOutcome::AlreadyDelivered] {
        assert_eq!(post(&engine, &event, "m").await.unwrap(), outcome);
    }
    dispatch(&engine, message("t1", "later", "hello")).await;
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:1".into()))
    );
}

/// Each removal lands after the older delivery was synced and before its wake and its link.
#[tokio::test(flavor = "current_thread")]
async fn a_removal_since_the_sync_refuses_the_wake_and_the_link_in_their_own_write() {
    use conn_source_control_core::registry::thread_keys::ThreadPullRequestKey;
    let key = ThreadPullRequestKey {
        host: "github.com".into(),
        repository: "o/r".into(),
        number: 7,
    };
    let url = "https://github.com/o/r/pull/7";
    for older in [change(1, 1, AT, upsert(1, "todo")), merged(1, 1, "m", true)] {
        for newer in [OrbitTaskChange::Unbound, OrbitTaskChange::Ended] {
            let db = TempDb::new("orbit-race");
            let (engine, _) = open(&db);
            dispatch(&engine, create("t1", "c1")).await;
            assert!(!apply(&engine, older.clone()).await.superseded);
            apply(&engine, change(1, 2, AT, newer)).await;

            let outcome = post(&engine, &older, "m").await.unwrap();
            assert_eq!(outcome, OrbitWakeOutcome::Superseded);
            let linked = engine.link_orbit_pull_request("t1", &key, url, &older);
            assert!(!linked.await.unwrap());
            let projection = engine.get_thread_projection("t1".into()).await.unwrap();
            assert_eq!(projection["runs"], json!([]));
            assert_eq!(projection["messages"], json!([]));
            assert_eq!(projection["thread"]["pullRequests"], json!([]));

            // Neither refusal is recorded: the task comes back, and both go through.
            let back = change(1, 3, AT, upsert(1, "todo"));
            apply(&engine, back.clone()).await;
            let linked = engine.link_orbit_pull_request("t1", &key, url, &back);
            assert!(linked.await.unwrap());
            assert_eq!(thread(&engine).await["pullRequests"][0]["number"], 7);
            let outcome = post(&engine, &back, "m").await.unwrap();
            assert_eq!(outcome, OrbitWakeOutcome::Posted);
        }
    }
}

/// An older state of a task the thread still owns changes nothing, but still wakes once.
#[tokio::test(flavor = "current_thread")]
async fn an_older_event_of_an_owned_task_still_wakes_and_an_older_removal_does_not() {
    let db = TempDb::new("orbit-older");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    apply(&engine, change(1, 2, AT, upsert(1, "new"))).await;
    let older = change(1, 1, AT, upsert(1, "old"));
    assert!(!apply(&engine, older.clone()).await.superseded);
    assert_eq!(stage(&engine).await, "new");
    let outcome = post(&engine, &older, "gate").await.unwrap();
    assert_eq!(outcome, OrbitWakeOutcome::Posted);

    apply(&engine, change(1, 4, AT, OrbitTaskChange::Unbound)).await;
    let late = apply(&engine, merged(1, 3, "m", true)).await;
    assert!(late.superseded && !late.settles);
}

#[test]
fn command_ids_differ_for_every_thread_task_event_and_purpose() {
    let ids = [
        orbit_wake_id("t1", 1, "m"),
        orbit_wake_id("t2", 1, "m"),
        orbit_wake_id("t1", 11, "m"),
        orbit_wake_id("t1", 1, "m:settle"),
        orbit_wake_id("t1:1", 1, "m"),
        orbit_wake_id("t1", 1, "1:m"),
        crate::scoped_id("orbit-task-settle", &["t1", "1", "m"]),
        crate::scoped_id("orbit-task-wake", &["t11", "", "m"]),
    ];
    let distinct: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(distinct.len(), ids.len());
    assert_eq!(orbit_wake_id("t1", 1, "m"), ids[0]);
}

async fn start_hanging_turn(engine: &SqliteEngine) {
    dispatch(engine, create("t1", "c1")).await;
    let mut stream = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut stream).await;
    dispatch(engine, message("t1", "hang", "hang")).await;
    until_provider_turn(&mut stream).await;
}

/// An Orbit wake steers into a running turn only when the live session supports non-interrupting
/// active steering, records its wake delivery and completion target on that run, and queues
/// without restarting when steering interrupts tools or crosses a provider switch.
#[tokio::test(flavor = "current_thread")]
async fn orbit_wake_steers_into_running_turn_only_when_session_keeps_its_tools() {
    for interrupts in [false, true] {
        let db = TempDb::new(&format!("orbit-steer-{interrupts}"));
        let provider = if interrupts {
            Arc::new(FakeProvider::new("claudeAgent"))
        } else {
            Arc::new(FakeProvider::new("claudeAgent").with_non_interrupting_steering())
        };
        let mut config = EngineConfig::new(db.path());
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.providers = vec![provider];
        config.host = Some(Arc::new(RecordingHost::default()));
        let engine = SqliteEngine::open(config).unwrap();
        start_hanging_turn(&engine).await;

        let event = merged(1, 1, "m", true);
        assert!(apply(&engine, event.clone()).await.settles);
        assert_eq!(
            post(&engine, &event, "m").await.unwrap(),
            OrbitWakeOutcome::Posted
        );

        if !interrupts {
            let proj = run_to_end(&engine, "t1", "run:t1:1").await;
            assert_eq!(
                engine
                    .await_orbit_settle_target(&completion(1, "m"))
                    .await
                    .unwrap(),
                Some(OrbitSettleTarget::AfterRun("run:t1:1".into()))
            );
            assert_eq!(
                proj["runs"].as_array().unwrap().len(),
                1,
                "wake joins the running turn without creating a queued run"
            );
            assert!(
                proj["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["text"].as_str().is_some_and(
                        |t| t.starts_with("steered:") && t.contains("The chain merged.")
                    )),
                "{proj}"
            );
            // Deleting the command receipt still keeps the wake delivered via
            // `orbit_task_wake_deliveries`.
            let wake_id = orbit_wake_id("t1", 1, "m");
            engine
                .inner()
                .write(move |tx| {
                    tx.sql()
                        .execute("DELETE FROM receipts WHERE command_id = ?1", [&wake_id])
                        .map_err(crate::store::err)?;
                    Ok(())
                })
                .await
                .unwrap();
            assert_eq!(
                post(&engine, &event, "m").await.unwrap(),
                OrbitWakeOutcome::AlreadyDelivered
            );
            assert_eq!(
                projection(&engine, "t1").await["runs"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        } else {
            let proj = projection(&engine, "t1").await;
            assert_eq!(run_of(&proj, "run:t1:1")["status"], "running");
            assert_eq!(run_of(&proj, "run:t1:2")["status"], "queued");
            assert_eq!(
                target(&engine, 1, "m").await,
                Some(OrbitSettleTarget::AfterRun("run:t1:2".into()))
            );
        }
    }

    // A thread whose configured provider differs from the running turn's queues the wake behind
    // the running turn rather than interrupting or restarting it.
    let db = TempDb::new("orbit-steer-provider-switch");
    let mut config = EngineConfig::new(db.path());
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![
        Arc::new(FakeProvider::new("claudeAgent").with_non_interrupting_steering()),
        Arc::new(FakeProvider::new("codex").with_non_interrupting_steering()),
    ];
    config.host = Some(Arc::new(RecordingHost::default()));
    let engine = SqliteEngine::open(config).unwrap();
    start_hanging_turn(&engine).await;
    engine
        .inner()
        .write(|tx| {
            let mut thread = tx.thread("t1")?.unwrap();
            thread["modelSelection"] = json!({"instanceId": "codex", "model": "gpt-5.4"});
            tx.append(crate::store::Draft::new(
                "t1",
                "thread.metadata-updated",
                thread,
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    let event = change(1, 1, AT, upsert(1, "reviewing"));
    apply(&engine, event.clone()).await;
    assert_eq!(
        post(&engine, &event, "gate").await.unwrap(),
        OrbitWakeOutcome::Posted
    );
    let proj = projection(&engine, "t1").await;
    assert_eq!(run_of(&proj, "run:t1:1")["status"], "running");
    assert_eq!(run_of(&proj, "run:t1:2")["status"], "queued");
}

#[tokio::test]
async fn failed_turn_rebinds_unread_orbit_wake_before_hub_redelivery() {
    check_failed_orbit_wake(false).await;
}

#[tokio::test]
async fn failed_turn_rebinds_provider_cancelled_orbit_wake() {
    check_failed_orbit_wake(true).await;
}

async fn check_failed_orbit_wake(cancelled: bool) {
    let db = TempDb::new(&format!("orbit-wake-failure-{cancelled}"));
    let (engine, provider) = open_with(
        &db,
        FakeProvider::new("claudeAgent")
            .with_non_interrupting_steering()
            .leaving_steers_unread(),
    );
    start_hanging_turn(&engine).await;
    let event = merged(1, 1, "m", true);
    assert!(apply(&engine, event.clone()).await.settles);
    assert_eq!(
        post(&engine, &event, "m").await.unwrap(),
        OrbitWakeOutcome::Posted
    );
    let id = orbit_wake_id("t1", 1, "m");
    fail_turn_with_unread_steer(&engine, &provider, &id, cancelled).await;
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:2".into()))
    );
    assert_eq!(
        post(&engine, &event, "m").await.unwrap(),
        OrbitWakeOutcome::AlreadyDelivered
    );
    on_thread(&engine, "queue.resume", "resume", json!({})).await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(run_statuses(&p).len(), 2);
    assert_eq!(run_for(&p, &id)["status"], "completed");
}

/// While a steered wake's outbox row is still in flight, completion settlement waits without
/// marking the completion kept; if the steer declines and queues a follow-up run (early or late),
/// the completion rebinds to that follow-up run.
#[tokio::test(flavor = "current_thread")]
async fn declined_steered_orbit_wake_rebinds_completion_and_blocks_premature_settle() {
    // 1. Early decline: target run ends while `provider-turn.steer` is paused in the outbox.
    let db = TempDb::new("orbit-steer-early-decline");
    let provider = Arc::new(FakeProvider::new("claudeAgent").with_non_interrupting_steering());
    let mut config = EngineConfig::new(db.path());
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![provider];
    config.host = Some(Arc::new(RecordingHost::default()));
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    start_hanging_turn(&engine).await;

    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).run_pause =
        Some(("provider-turn.steer", paused_tx, release_rx));

    let event = merged(1, 1, "m", true);
    assert!(apply(&engine, event.clone()).await.settles);
    assert_eq!(
        post(&engine, &event, "m").await.unwrap(),
        OrbitWakeOutcome::Posted
    );
    paused_rx.await.unwrap();
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:1".into()))
    );

    // Stop run 1 while the steer effect is paused.
    on_thread(
        &engine,
        "run.interrupt",
        "stop",
        json!({"runId": "run:t1:1"}),
    )
    .await;
    run_to_end(&engine, "t1", "run:t1:1").await;

    // Direct settlement is rejected while the steer effect is unsettled, and completion stays
    // pending (not marked kept).
    let done = completion(1, "m");
    let err = engine
        .settle_orbit_completion(&done, Some("run:t1:1"))
        .await
        .unwrap_err();
    assert!(err.contains("still in flight"), "{err}");
    assert!(!is_settled(&engine).await);
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:1".into()))
    );

    // `await_orbit_settle_target` waits until the paused steer settles and reports the rebound
    // follow-up run.
    let waiter = {
        let engine = Arc::clone(&engine);
        let done = done.clone();
        tokio::spawn(async move { engine.await_orbit_settle_target(&done).await })
    };
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    let _ = release_tx.send(());

    let rebound = waiter.await.unwrap().unwrap();
    assert_eq!(
        rebound,
        Some(OrbitSettleTarget::AfterRun("run:t1:2".into()))
    );

    // 2. Late decline (`steer.declined`): completion rebinds to the queued follow-up run.
    let db = TempDb::new("orbit-steer-late-decline");
    let provider = Arc::new(
        FakeProvider::new("claudeAgent")
            .with_non_interrupting_steering()
            .declining_steers_late(),
    );
    let mut config = EngineConfig::new(db.path());
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![provider];
    config.host = Some(Arc::new(RecordingHost::default()));
    let engine = SqliteEngine::open(config).unwrap();
    start_hanging_turn(&engine).await;

    let event = merged(1, 1, "m", true);
    assert!(apply(&engine, event.clone()).await.settles);
    assert_eq!(
        post(&engine, &event, "m").await.unwrap(),
        OrbitWakeOutcome::Posted
    );
    for _ in 0..200 {
        if target(&engine, 1, "m").await == Some(OrbitSettleTarget::AfterRun("run:t1:2".into())) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:2".into()))
    );
    let proj = projection(&engine, "t1").await;
    assert_eq!(run_of(&proj, "run:t1:2")["status"], "queued");
}

/// Promoting a queued Orbit wake into an active run moves the completion target onto that run,
/// both on the same provider and across a provider switch.
#[tokio::test(flavor = "current_thread")]
async fn promoting_a_queued_orbit_wake_rebinds_its_completion() {
    let db = TempDb::new("orbit-promote-rebind");
    let (engine, _) = open(&db);
    start_hanging_turn(&engine).await;
    let event = merged(1, 1, "m", true);
    assert!(apply(&engine, event.clone()).await.settles);
    assert_eq!(
        post(&engine, &event, "m").await.unwrap(),
        OrbitWakeOutcome::Posted
    );
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:2".into()))
    );
    on_thread(
        &engine,
        "queued-message.promote-to-steer",
        "promote",
        json!({"queuedRunId": "run:t1:2", "targetRunId": "run:t1:1"}),
    )
    .await;
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:1".into()))
    );

    // Cross-provider promotion cancels the queued wake and dispatches a restart run on the
    // selected provider; the pending completion must rebind to that new run.
    let db = TempDb::new("orbit-promote-cross-provider-rebind");
    let mut config = EngineConfig::new(db.path());
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![
        Arc::new(FakeProvider::new("claudeAgent").with_non_interrupting_steering()),
        Arc::new(FakeProvider::new("codex").with_non_interrupting_steering()),
    ];
    config.host = Some(Arc::new(RecordingHost::default()));
    let engine = SqliteEngine::open(config).unwrap();
    start_hanging_turn(&engine).await;
    engine
        .inner()
        .write(|tx| {
            let mut thread = tx.thread("t1")?.unwrap();
            thread["modelSelection"] = json!({"instanceId": "codex", "model": "gpt-5.4"});
            tx.append(crate::store::Draft::new(
                "t1",
                "thread.metadata-updated",
                thread,
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    let event = merged(1, 1, "m", true);
    assert!(apply(&engine, event.clone()).await.settles);
    assert_eq!(
        post(&engine, &event, "m").await.unwrap(),
        OrbitWakeOutcome::Posted
    );
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:2".into()))
    );
    on_thread(
        &engine,
        "queued-message.promote-to-steer",
        "promote-cross",
        json!({"queuedRunId": "run:t1:2", "targetRunId": "run:t1:1"}),
    )
    .await;
    assert_eq!(
        target(&engine, 1, "m").await,
        Some(OrbitSettleTarget::AfterRun("run:t1:3".into()))
    );
    let proj = projection(&engine, "t1").await;
    assert_eq!(run_of(&proj, "run:t1:2")["status"], "cancelled");
    assert_eq!(run_of(&proj, "run:t1:3")["providerInstanceId"], "codex");
}

/// If a turn completes while a steered wake is still pending and `steer_turn` rejects afterwards
/// (as Codex can when `turn/steer` loses a race against turn completion), `end_run` atomically
/// rebinds the completion and the late rejection deduplicates on the shared attempt receipt
/// instead of creating a duplicate run — even if the first follow-up run was cancelled.
#[tokio::test(flavor = "current_thread")]
async fn unread_steer_racing_with_late_rejection_delivers_wake_once() {
    for cancel_follow_up in [false, true] {
        let db = TempDb::new(if cancel_follow_up {
            "orbit-steer-race-cancelled"
        } else {
            "orbit-steer-race-completed"
        });
        let answer_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let provider = Arc::new(
            FakeProvider::new("claudeAgent")
                .with_non_interrupting_steering()
                .leaving_steers_unread()
                .with_answer_gate(answer_gate.clone()),
        );
        let mut config = EngineConfig::new(db.path());
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: ROOT.into(),
        }];
        config.providers = vec![provider.clone()];
        config.host = Some(Arc::new(RecordingHost::default()));
        let engine = SqliteEngine::open(config).unwrap();
        start_hanging_turn(&engine).await;

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *crate::lock(&provider.steer_receipt) = Some((entered_tx, release_rx));

        let event = merged(1, 1, "m", true);
        assert!(apply(&engine, event.clone()).await.settles);
        assert_eq!(
            post(&engine, &event, "m").await.unwrap(),
            OrbitWakeOutcome::Posted
        );
        entered_rx.await.unwrap();

        // Wait until the provider's `steer.updated(pending)` event is persisted (matching Codex's
        // window between emitting `pending` and receiving `turn/steer` rejection).
        let wake_item_id = format!("turn-item:{}", orbit_wake_id("t1", 1, "m"));
        for _ in 0..200 {
            let proj = projection(&engine, "t1").await;
            if proj["turnItems"]
                .as_array()
                .and_then(|items| items.iter().find(|i| i["id"] == wake_item_id))
                .is_some_and(|item| item["status"] == "pending")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        if cancel_follow_up {
            // Queue a message ahead of `end_run` so the unread steer requeues as queued `run:t1:3`
            // behind `run:t1:2`, allowing us to cancel `run:t1:3` before `steer_turn` rejects.
            dispatch(
                &engine,
                json!({
                    "type": "message.dispatch",
                    "commandId": "other-queued",
                    "threadId": "t1",
                    "messageId": "other-queued",
                    "text": "hold-me",
                    "attachments": [],
                    "dispatchMode": {"type": "queue_after_active"},
                    "createdBy": "user",
                    "creationSource": "web",
                }),
            )
            .await;
        }

        // Turn 1 completes while `steer_turn` is still in flight and the steer item is pending.
        engine
            .inner()
            .end_run_for_test("t1", "run:t1:1", "completed")
            .await;

        let expected_follow_up = if cancel_follow_up {
            "run:t1:3"
        } else {
            "run:t1:2"
        };
        let expected_runs = if cancel_follow_up { 3 } else { 2 };

        // Rebind happened atomically inside `end_run`.
        assert_eq!(
            target(&engine, 1, "m").await,
            Some(OrbitSettleTarget::AfterRun(expected_follow_up.into()))
        );

        if cancel_follow_up {
            on_thread(
                &engine,
                "queued-run.cancel",
                "cancel-follow-up",
                json!({"runId": expected_follow_up}),
            )
            .await;
            assert_eq!(
                run_of(&projection(&engine, "t1").await, expected_follow_up)["status"],
                "cancelled"
            );
        }

        // Now `steer_turn` rejects late: the shared attempt receipt must suppress a duplicate run
        // even when `expected_follow_up` is already cancelled, and then the lane drains cleanly.
        provider.set_steering(false);
        let _ = release_tx.send(());
        assert_eq!(
            engine
                .await_orbit_settle_target(&completion(1, "m"))
                .await
                .unwrap(),
            Some(OrbitSettleTarget::AfterRun(expected_follow_up.into()))
        );
        if !cancel_follow_up {
            answer_gate.add_permits(1);
            run_to_end(&engine, "t1", expected_follow_up).await;
        }

        let proj = projection(&engine, "t1").await;
        assert_eq!(
            proj["runs"].as_array().unwrap().len(),
            expected_runs,
            "late steer rejection must not create a duplicate wake run: {proj}"
        );
    }
}
