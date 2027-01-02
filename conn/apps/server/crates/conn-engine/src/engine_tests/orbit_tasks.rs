//! The Orbit tasks a thread owns: which change wins, and when a finished chain settles.

use conn_contract::ThreadOrbitTask;

use super::*;
use crate::{
    OrbitAgentTurn, OrbitChainEnd, OrbitCompletion, OrbitResult, OrbitSettleTarget,
    OrbitTaskChange, OrbitTaskSync, OrbitTasksSynced, OrbitWakeOutcome, orbit_wake_id,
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
fn wake(task_id: i64, key: &str) -> conn_contract::Command {
    let id = orbit_wake_id("t1", task_id, key);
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
    engine
        .post_orbit_wake(wake(sync.task_id, key), sync, key, None)
        .await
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
    assert!(
        !engine
            .keep_orbit_completion(&done, "run:t1:1")
            .await
            .unwrap()
    );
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

    assert!(
        !engine
            .keep_orbit_completion(&done, "run:t1:1")
            .await
            .unwrap()
    );
    assert_eq!(completion_outcome(&engine, "m").await, "pending");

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
        if cancel_follow_up {
            assert!(
                engine
                    .keep_orbit_completion(&completion(1, "m"), expected_follow_up)
                    .await
                    .unwrap()
            );
            assert_eq!(completion_outcome(&engine, "m").await, "kept");
        } else {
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

async fn deliver(engine: &SqliteEngine, sync: &OrbitTaskSync, key: &str) {
    assert!(!apply(engine, sync.clone()).await.superseded);
    assert_eq!(
        post(engine, sync, key).await.unwrap(),
        OrbitWakeOutcome::Posted
    );
}

#[tokio::test]
async fn queued_burst_keeps_only_the_merge_and_settles_after_it_runs_once() {
    let db = TempDb::new("orbit-burst");
    let (engine, _) = open(&db);
    start_hanging_turn(&engine).await;
    let stalled = change(1, 1, AT, upsert(1, "turn_stalled"));
    let published = change(1, 2, AT, upsert(1, "pr_published"));
    deliver(&engine, &stalled, "a").await;
    deliver(&engine, &published, "b").await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run_of(&p, "run:t1:2")["status"], "cancelled");
    assert_eq!(run_of(&p, "run:t1:3")["status"], "queued");
    // Delivery survives both cancellation and command receipt expiry.
    engine
        .inner()
        .write(|tx| {
            tx.sql()
                .execute(
                    "DELETE FROM receipts WHERE command_id = ?1",
                    [orbit_wake_id("t1", 1, "a")],
                )
                .map_err(crate::store::err)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        post(&engine, &stalled, "a").await.unwrap(),
        OrbitWakeOutcome::AlreadyDelivered
    );
    assert_eq!(
        post(&engine, &stalled, "late").await.unwrap(),
        OrbitWakeOutcome::Superseded
    );
    deliver(&engine, &change(1, 3, AT, upsert(1, "turn_stalled")), "c").await;
    let end = merged(1, 4, "d", true);
    assert!(apply(&engine, end.clone()).await.settles);
    let p = projection(&engine, "t1").await;
    for id in ["run:t1:2", "run:t1:3", "run:t1:4"] {
        assert_eq!(run_of(&p, id)["status"], "cancelled");
    }
    deliver(&engine, &end, "d").await;
    assert_eq!(
        post(&engine, &end, "d").await.unwrap(),
        OrbitWakeOutcome::AlreadyDelivered
    );
    let last = "run:t1:5";
    assert_eq!(
        target(&engine, 1, "d").await,
        Some(OrbitSettleTarget::AfterRun(last.into()))
    );
    assert_eq!(
        run_of(&projection(&engine, "t1").await, last)["status"],
        "queued"
    );
    engine
        .inner()
        .end_run_for_test("t1", "run:t1:1", "completed")
        .await;
    let p = run_to_end(&engine, "t1", last).await;
    assert_eq!(run_statuses(&p).len(), 5);
    assert_eq!(run_of(&p, last)["status"], "completed");
    engine
        .settle_orbit_completion(&completion(1, "d"), Some(last))
        .await
        .unwrap();
    assert!(is_settled(&engine).await);
    assert_eq!(target(&engine, 1, "d").await, None);
}

#[tokio::test]
async fn a_new_steer_cancels_the_old_follow_up_and_ended_cancels_its_replacement() {
    let db = TempDb::new("orbit-declined-replaced");
    let (engine, _) = open_with(
        &db,
        FakeProvider::new("claudeAgent")
            .with_non_interrupting_steering()
            .declining_steers_late(),
    );
    start_hanging_turn(&engine).await;
    deliver(&engine, &change(1, 1, AT, upsert(1, "turn_stalled")), "a").await;
    let p = until_projected(&engine, "t1", |p| p["runs"][1]["status"] == "queued").await;
    assert_eq!(p["runs"][1]["steerFollowUpOfRunId"], "run:t1:1");

    // Pause the second steer before the provider can decline it. Admission alone must
    // retire the first follow-up, even though no replacement run exists yet.
    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).run_pause =
        Some(("provider-turn.steer", paused_tx, release_rx));
    deliver(&engine, &change(1, 2, AT, upsert(1, "pr_published")), "b").await;
    paused_rx.await.unwrap();
    let p = projection(&engine, "t1").await;
    assert_eq!(run_statuses(&p).len(), 2);
    assert_eq!(p["runs"][0]["status"], "running");
    assert_eq!(p["runs"][1]["status"], "cancelled");
    release_tx.send(()).unwrap();
    let p = until_projected(&engine, "t1", |p| p["runs"][2]["status"] == "queued").await;
    assert_eq!(p["runs"][2]["steerFollowUpOfRunId"], "run:t1:1");
    apply(&engine, change(1, 3, AT, OrbitTaskChange::Ended)).await;
    assert_eq!(
        projection(&engine, "t1").await["runs"][2]["status"],
        "cancelled"
    );
}

#[tokio::test]
async fn a_decline_after_a_newer_steer_never_creates_the_old_follow_up() {
    let db = TempDb::new("orbit-decline-after-replacement");
    let (engine, _) = open_with(
        &db,
        FakeProvider::new("claudeAgent")
            .with_non_interrupting_steering()
            .declining_steers_late(),
    );
    start_hanging_turn(&engine).await;
    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).run_pause =
        Some(("provider-turn.steer", paused_tx, release_rx));
    deliver(&engine, &change(1, 1, AT, upsert(1, "turn_stalled")), "a").await;
    paused_rx.await.unwrap();
    deliver(&engine, &change(1, 2, AT, upsert(1, "pr_published")), "b").await;
    release_tx.send(()).unwrap();
    let latest = orbit_wake_id("t1", 1, "b");
    let p = until_projected(&engine, "t1", |p| {
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["userMessageId"] == latest)
    })
    .await;
    assert_eq!(run_statuses(&p).len(), 2);
    assert_eq!(p["runs"][1]["steerFollowUpOfRunId"], "run:t1:1");
}

#[tokio::test]
async fn unread_steers_recover_only_the_latest_wake_of_a_still_owned_task() {
    let db = TempDb::new("orbit-unread-replaced");
    let (engine, provider) = open_with(
        &db,
        FakeProvider::new("claudeAgent")
            .with_non_interrupting_steering()
            .leaving_steers_unread(),
    );
    start_hanging_turn(&engine).await;
    for (task, sequence, key) in [(1, 1, "a"), (2, 1, "b"), (3, 1, "c"), (1, 2, "d")] {
        deliver(
            &engine,
            &change(task, sequence, AT, upsert(task, "review")),
            key,
        )
        .await;
        unread_steer(&engine, &provider, &orbit_wake_id("t1", task, key), false).await;
    }
    apply(&engine, change(2, 2, AT, OrbitTaskChange::Ended)).await;
    apply(&engine, change(3, 2, AT, OrbitTaskChange::Unbound)).await;
    // A new ownership cannot revive the unread steer from the old one.
    apply(&engine, change(3, 3, AT, upsert(3, "review"))).await;
    let p = fail_first_provider_turn(&engine, &provider, "provider_error").await;
    assert_eq!(run_statuses(&p).len(), 2);
    assert_eq!(p["runs"][1]["userMessageId"], orbit_wake_id("t1", 1, "d"));
    assert_eq!(p["runs"][1]["queueHeld"], true);
    apply(&engine, change(1, 3, AT, OrbitTaskChange::Unbound)).await;
    assert_eq!(
        projection(&engine, "t1").await["runs"][1]["status"],
        "cancelled"
    );
}

#[tokio::test]
async fn unbinding_one_task_preserves_other_tasks_and_user_messages() {
    let db = TempDb::new("orbit-unbind-queue");
    let (engine, _) = open(&db);
    start_hanging_turn(&engine).await;
    for task in [1, 2] {
        deliver(
            &engine,
            &change(task, 2, AT, upsert(task, "review")),
            &format!("event-{task}"),
        )
        .await;
    }
    let mut user = message("t1", "later", "hello");
    user["dispatchMode"] = json!({"type": "queue_after_active"});
    dispatch(&engine, user).await;
    apply(&engine, change(1, 1, LATER, OrbitTaskChange::Unbound)).await;
    assert_eq!(
        projection(&engine, "t1").await["runs"][1]["status"],
        "queued"
    );
    apply(&engine, change(1, 2, LATER, OrbitTaskChange::Unbound)).await;
    let p = projection(&engine, "t1").await;
    assert_eq!(p["runs"][0]["status"], "running");
    assert_eq!(p["runs"][1]["status"], "cancelled");
    assert_eq!(p["runs"][2]["status"], "queued");
    assert_eq!(p["runs"][3]["status"], "queued");
}

#[tokio::test]
async fn a_later_end_sync_preserves_a_queued_terminal_wake() {
    let db = TempDb::new("orbit-end-repeated");
    let (engine, _) = open(&db);
    start_hanging_turn(&engine).await;
    deliver(&engine, &change(1, 1, AT, upsert(1, "review")), "a").await;
    deliver(
        &engine,
        &change(1, 1, AT, OrbitTaskChange::Ended),
        "cancelled",
    )
    .await;
    apply(&engine, change(1, 2, AT, OrbitTaskChange::Ended)).await;
    let p = projection(&engine, "t1").await;
    assert_eq!(p["runs"][1]["status"], "cancelled");
    assert_eq!(p["runs"][2]["status"], "queued");
    engine
        .inner()
        .end_run_for_test("t1", "run:t1:1", "completed")
        .await;
    let p = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(p["runs"][2]["status"], "completed");
}

#[tokio::test]
async fn queue_drain_and_failed_provider_check_skip_stale_wakes() {
    for failed in [false, true] {
        let db = TempDb::new(&format!("orbit-stale-head-{failed}"));
        let (engine, _) = open(&db);
        start_hanging_turn(&engine).await;
        deliver(&engine, &change(1, 1, AT, upsert(1, "review")), "first").await;
        deliver(&engine, &change(2, 1, AT, upsert(2, "review")), "next").await;
        // Simulate persisted state that missed eager cancellation. In the failure case
        // only the stale head uses the failed provider.
        engine.inner().write(move |tx| {
            if failed {
                tx.sql().execute(
                    "INSERT INTO orbit_task_wake_deliveries
                     (thread_id, event_key, run_id, wake_id, task_id, sequence, updated_at, is_terminal)
                     VALUES ('t1', 'newer', 'run:t1:1', 'steered', 1, 2, ?1, 0)", [AT]
                ).map_err(crate::store::err)?;
                let mut next = tx.entity("t1", "runs", "run:t1:3")?.unwrap();
                next["modelSelection"]["instanceId"] = json!("other");
                tx.append(crate::store::Draft::new("t1", "run.updated", next))?;
                assert!(!crate::commands::next_runs_on_failed_provider(tx, "t1", "run:t1:1")?);
                assert_eq!(tx.entity("t1", "runs", "run:t1:2")?.unwrap()["status"], "cancelled");
            } else {
                tx.sql().execute(
                    "UPDATE orbit_tasks SET sequence = 2, removed = 1, task = NULL
                     WHERE thread_id = 't1' AND task_id = 1", []
                ).map_err(crate::store::err)?;
            }
            Ok(())
        }).await.unwrap();
        if !failed {
            engine
                .inner()
                .end_run_for_test("t1", "run:t1:1", "completed")
                .await;
            let p = run_to_end(&engine, "t1", "run:t1:3").await;
            assert_eq!(p["runs"][1]["status"], "cancelled");
            assert_eq!(p["runs"][2]["status"], "completed");
        }
    }
}

#[tokio::test]
async fn upgrading_wake_deliveries_preserves_old_receipts_and_versions_new_wakes() {
    let db = TempDb::new("orbit-upgrade");
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.execute_batch(
        "CREATE TABLE orbit_task_wake_deliveries (
           thread_id TEXT NOT NULL, event_key TEXT NOT NULL, run_id TEXT NOT NULL,
           PRIMARY KEY(thread_id, event_key)
         ) WITHOUT ROWID;
         INSERT INTO orbit_task_wake_deliveries VALUES ('t1', 'old', 'origin');",
    )
    .unwrap();
    drop(conn);
    let (engine, _) = open(&db);
    start_hanging_turn(&engine).await;
    let event = change(1, 1, AT, upsert(1, "review"));
    assert_eq!(
        post(&engine, &event, "old").await.unwrap(),
        OrbitWakeOutcome::AlreadyDelivered
    );
    assert_eq!(
        engine
            .orbit_wake_origin_run(&completion(1, "old"))
            .await
            .unwrap()
            .as_deref(),
        Some("origin")
    );
    deliver(&engine, &event, "new").await;
    apply(&engine, change(1, 2, AT, OrbitTaskChange::Unbound)).await;
    assert_eq!(
        projection(&engine, "t1").await["runs"][1]["status"],
        "cancelled"
    );
}

async fn completion_outcome(engine: &SqliteEngine, event: &'static str) -> String {
    engine
        .inner()
        .write(move |tx| {
            tx.sql().query_row(
            "SELECT outcome FROM orbit_task_completions WHERE thread_id = 't1' AND event_key = ?1",
            [event], |row| row.get(0),
        ).map_err(crate::store::err)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn cancelled_merge_is_kept_and_startup_repairs_a_previously_orphaned_target() {
    let db = TempDb::new("orbit-kept-cancelled");
    let (engine, _) = open(&db);
    start_hanging_turn(&engine).await;
    let end = merged(1, 1, "m", true);
    deliver(&engine, &end, "m").await;
    on_thread(
        &engine,
        "queued-run.cancel",
        "cancel",
        json!({"runId":"run:t1:2"}),
    )
    .await;
    assert_eq!(completion_outcome(&engine, "m").await, "kept");
    assert_eq!(target(&engine, 1, "m").await, None);
    assert!(!apply(&engine, end.clone()).await.settles);
    assert_eq!(
        post(&engine, &end, "m").await.unwrap(),
        OrbitWakeOutcome::AlreadyDelivered
    );
    assert!(!is_settled(&engine).await);

    // Reproduce an older store that lost the watcher before it recorded the refusal.
    // A second queued wake and a wake still awaiting admission must stay pending.
    deliver(&engine, &merged(2, 1, "queued", true), "queued").await;
    apply(&engine, merged(3, 1, "unsent", true)).await;
    let old = Arc::downgrade(engine.inner());
    engine.shutdown().await;
    drop(engine);
    old_tasks_end(old).await;
    rusqlite::Connection::open(db.path())
        .unwrap()
        .execute(
            "UPDATE orbit_task_completions SET outcome = 'pending' WHERE event_key = 'm'",
            [],
        )
        .unwrap();
    let (engine, _) = open(&db);
    assert_eq!(completion_outcome(&engine, "m").await, "kept");
    assert_eq!(completion_outcome(&engine, "queued").await, "pending");
    assert_eq!(completion_outcome(&engine, "unsent").await, "pending");
    assert_eq!(
        engine.pending_orbit_settlements().await.unwrap(),
        vec![(completion(2, "queued"), "run:t1:3".into())]
    );
    assert!(!is_settled(&engine).await);
}

#[tokio::test]
async fn unsuccessful_completion_targets_leave_no_pending_settlement() {
    for status in ["failed", "interrupted", "cancelled"] {
        let db = TempDb::new(&format!("orbit-kept-{status}"));
        let (engine, _) = open(&db);
        start_hanging_turn(&engine).await;
        assert!(apply(&engine, merged(1, 1, "end", false)).await.settles);
        assert_eq!(completion_outcome(&engine, "end").await, "pending");
        engine
            .inner()
            .end_run_for_test("t1", "run:t1:1", status)
            .await;
        assert_eq!(completion_outcome(&engine, "end").await, "kept", "{status}");
        assert_eq!(target(&engine, 1, "end").await, None);
        assert!(!is_settled(&engine).await);
    }
}

#[tokio::test]
async fn superseded_steers_are_retired_before_the_provider_receives_them() {
    let db = TempDb::new("orbit-skip-steers");
    let (engine, provider) = open_with(
        &db,
        FakeProvider::new("claudeAgent")
            .with_non_interrupting_steering()
            .leaving_steers_unread(),
    );
    start_hanging_turn(&engine).await;
    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_before_turn_pause =
        Some((paused_tx, release_rx));
    let first = change(1, 1, AT, upsert(1, "turn_stalled"));
    deliver(&engine, &first, "claimed").await;
    paused_rx.await.unwrap();
    let second = change(1, 2, AT, upsert(1, "pr_published"));
    deliver(&engine, &second, "pending").await;
    deliver(&engine, &change(2, 1, AT, upsert(2, "review")), "other").await;
    let mut human = message("t1", "human", "Keep this instruction");
    human["dispatchMode"] = json!({"type":"steer_active","targetRunId":"run:t1:1"});
    dispatch(&engine, human).await;
    let status = || {
        engine.inner().read(|store| {
            store
                .raw()
                .query_row(
                    "SELECT status FROM effect_outbox WHERE effect_type = 'provider-turn.steer'
             AND payload ->> '$.messageId' = ?1",
                    [orbit_wake_id("t1", 1, "pending")],
                    |row| row.get::<_, String>(0),
                )
                .map_err(crate::store::err)
        })
    };
    assert_eq!(status().await.unwrap(), "pending");
    assert_eq!(
        post(&engine, &second, "pending").await.unwrap(),
        OrbitWakeOutcome::AlreadyDelivered
    );
    deliver(&engine, &merged(1, 3, "last", true), "last").await;
    assert_eq!(status().await.unwrap(), "cancelled");
    release_tx.send(()).unwrap();
    for id in [
        orbit_wake_id("t1", 2, "other"),
        "message:human".into(),
        orbit_wake_id("t1", 1, "last"),
    ] {
        unread_steer(&engine, &provider, &id, false).await;
    }
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        3
    );
    assert_eq!(run_statuses(&projection(&engine, "t1").await).len(), 1);
}

#[tokio::test]
async fn editing_a_queued_merge_keeps_its_receipt_and_retires_its_settlement() {
    let db = TempDb::new("orbit-edit");
    let (engine, _) = open(&db);
    start_hanging_turn(&engine).await;
    let end = merged(1, 1, "merge", true);
    deliver(&engine, &end, "merge").await;
    on_thread(
        &engine,
        "queued-run.edit",
        "edit",
        json!({"runId":"run:t1:2","text":"Review the results"}),
    )
    .await;
    assert_eq!(completion_outcome(&engine, "merge").await, "kept");
    engine
        .inner()
        .write(|tx| {
            tx.sql()
                .execute(
                    "DELETE FROM receipts WHERE command_id = ?1",
                    [orbit_wake_id("t1", 1, "merge")],
                )
                .map_err(crate::store::err)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        post(&engine, &end, "merge").await.unwrap(),
        OrbitWakeOutcome::AlreadyDelivered
    );
    apply(&engine, change(1, 2, AT, OrbitTaskChange::Unbound)).await;
    assert_eq!(
        projection(&engine, "t1").await["runs"][1]["status"],
        "queued"
    );
    engine
        .inner()
        .end_run_for_test("t1", "run:t1:1", "completed")
        .await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(p["runs"][1]["status"], "completed");
    assert_eq!(
        p["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == orbit_wake_id("t1", 1, "merge"))
            .unwrap()["text"],
        "Review the results"
    );
}

#[tokio::test]
async fn editing_a_merge_with_a_legacy_delivery_retires_its_completion() {
    let db = TempDb::new("orbit-edit-legacy");
    let (engine, _) = open(&db);
    start_hanging_turn(&engine).await;
    let end = merged(1, 1, "merge", true);
    deliver(&engine, &end, "merge").await;
    // A migrated receipt has only the event key and original run.
    engine
        .inner()
        .write(|tx| {
            tx.sql()
                .execute_batch(
                    "UPDATE orbit_task_wake_deliveries SET wake_id = NULL, task_id = NULL,
               sequence = NULL, updated_at = NULL, is_terminal = NULL;
             DELETE FROM receipts;",
                )
                .map_err(crate::store::err)
        })
        .await
        .unwrap();
    on_thread(
        &engine,
        "queued-run.edit",
        "edit",
        json!({"runId":"run:t1:2","text":"Review the results"}),
    )
    .await;
    assert_eq!(completion_outcome(&engine, "merge").await, "kept");
    let p = projection(&engine, "t1").await;
    let edited = p["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["runId"] == "run:t1:2")
        .unwrap();
    assert_eq!(edited["creationSource"], "web");
    assert_ne!(edited["activeWake"], true);
    assert_eq!(
        post(&engine, &end, "merge").await.unwrap(),
        OrbitWakeOutcome::AlreadyDelivered
    );
}

#[tokio::test]
async fn orbit_steer_retries_a_locked_final_check_before_sending_once() {
    let db = TempDb::new("orbit-steer-busy");
    let (engine, provider) = open_with(
        &db,
        FakeProvider::new("claudeAgent").with_non_interrupting_steering(),
    );
    start_hanging_turn(&engine).await;
    let (paused, ready) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_before_turn_pause = Some((paused, resume));
    deliver(&engine, &merged(1, 1, "merge", true), "merge").await;
    ready.await.unwrap();
    engine
        .inner()
        .db(|store| store.raw().busy_timeout(Duration::from_millis(1)))
        .await
        .unwrap();
    let locker = rusqlite::Connection::open(db.path()).unwrap();
    locker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_backoff_entered = Some(entered);
    release.send(()).unwrap();
    timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    locker.execute_batch("COMMIT").unwrap();
    let p = run_to_end(&engine, "t1", "run:t1:1").await;
    assert_eq!(p["runs"][0]["status"], "completed");
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        settled_statuses(&db, "provider-turn.steer").await,
        ["succeeded"]
    );
}

#[tokio::test]
async fn restart_keeps_completed_targets_whose_steers_never_reached_the_provider() {
    let db = TempDb::new("orbit-restart-undelivered");
    let (engine, provider) = open_with(
        &db,
        FakeProvider::new("claudeAgent").with_non_interrupting_steering(),
    );
    start_hanging_turn(&engine).await;
    let (paused, ready) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).run_pause =
        Some(("provider-turn.steer", paused, resume));
    deliver(&engine, &merged(1, 1, "running", true), "running").await;
    ready.await.unwrap();
    deliver(&engine, &merged(2, 1, "pending", true), "pending").await;
    engine
        .inner()
        .end_run_for_test("t1", "run:t1:1", "completed")
        .await;
    assert_eq!(
        outbox_statuses(&db, "provider-turn.steer"),
        ["running", "pending"]
    );
    assert_eq!(engine.pending_orbit_settlements().await.unwrap().len(), 2);
    drop(engine);
    let (engine, _) = open(&db);
    let _ = release.send(());
    assert_eq!(
        outbox_statuses(&db, "provider-turn.steer"),
        ["cancelled", "cancelled"]
    );
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    for key in ["running", "pending"] {
        assert_eq!(completion_outcome(&engine, key).await, "kept");
    }
    assert!(engine.pending_orbit_settlements().await.unwrap().is_empty());
    assert!(!is_settled(&engine).await);
}

/// The turn `run` of an agent in thread `agent` of the task instance.
fn turn(agent: &str, run: &str) -> OrbitAgentTurn {
    OrbitAgentTurn {
        environment_id: "env-task".into(),
        thread_id: agent.into(),
        run_id: run.into(),
        role: "implementer".into(),
        title: "Implementer agent · T".into(),
    }
}

async fn attach(
    engine: &SqliteEngine,
    sync: &OrbitTaskSync,
    turn: &OrbitAgentTurn,
) -> Option<String> {
    engine
        .attach_orbit_agent("t1", sync, turn, "Task copy", None)
        .await
        .unwrap()
}

/// Task `id` at delivery `sequence`, as the thread owns it then.
async fn owned(engine: &SqliteEngine, id: i64, sequence: u64) -> OrbitTaskSync {
    let sync = change(id, sequence, AT, upsert(id, "running"));
    apply(engine, sync.clone()).await;
    sync
}

async fn subagent(engine: &SqliteEngine, id: &str) -> Value {
    let rows = engine.subagent_rows("t1").await.unwrap();
    rows.into_iter().find(|row| row["id"] == id).unwrap()
}

async fn ends(engine: &SqliteEngine, command: &str, task: &str, result: &str) {
    engine
        .remote_task(remote(
            command,
            "delegated_task.remote.complete",
            json!({"taskId": task, "status": "completed", "result": result, "stoppedThere": "ran-out"}),
        ))
        .await
        .unwrap();
}

/// How many messages to the thread hold `text`.
async fn told(engine: &SqliteEngine, text: &str) -> usize {
    projection(engine, "t1").await["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .filter(|message| message["text"].as_str().is_some_and(|t| t.contains(text)))
        .count()
}

#[tokio::test(flavor = "current_thread")]
async fn an_orbit_agent_turn_is_attached_once_to_an_idle_owner_and_wakes_it() {
    let db = TempDb::new("orbit-agent-attach");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    let first = turn("agent", "run:agent:1");
    let ready = owned(&engine, 1, 1).await;
    post(&engine, &ready, "ready:1").await.unwrap();
    run_to_end(&engine, "t1", "run:t1:1").await;
    let task = attach(&engine, &ready, &first).await.unwrap();
    assert_eq!(
        task,
        "node:delegated-task:orbit-task-agent:1:env-task:agent:run:agent:1"
    );
    let row = subagent(&engine, &task).await;
    assert_eq!(row["runId"], "run:t1:1", "the latest run holds it");
    assert_eq!(row["completionWake"], "always");
    assert_eq!(row["status"], "running");
    assert_eq!(
        row["remoteChild"],
        json!({"environmentId": "env-task", "threadId": "agent", "label": "Task copy",
            "title": "Implementer agent · T", "runId": "run:agent:1"})
    );
    assert_eq!(
        engine.open_remote_tasks(10).await.unwrap(),
        [("t1".to_owned(), task.clone())]
    );

    // A retry changes nothing, also after every receipt expired.
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    assert!(conn.execute("DELETE FROM receipts", []).unwrap() > 0);
    drop(conn);
    assert_eq!(attach(&engine, &ready, &first).await.as_ref(), Some(&task));
    assert_eq!(engine.subagent_rows("t1").await.unwrap().len(), 1);

    ends(&engine, "done-1", &task, "Summary of turn one").await;
    run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(told(&engine, "Summary of turn one").await, 1);
    // The end was told, so a late retry says so and follows nothing again.
    assert_eq!(attach(&engine, &ready, &first).await.as_ref(), Some(&task));
    assert!(engine.open_remote_tasks(10).await.unwrap().is_empty());

    // The agent's next turn is a task of its own. An older event about another turn is not.
    let later = owned(&engine, 1, 3).await;
    let second = turn("agent", "run:agent:2");
    let next = attach(&engine, &later, &second).await.unwrap();
    assert_eq!(subagent(&engine, &next).await["runId"], "run:t1:2");
    let late = change(1, 2, AT, upsert(1, "running"));
    assert_eq!(
        attach(&engine, &late, &turn("agent", "run:agent:0")).await,
        None
    );
    assert_eq!(engine.subagent_rows("t1").await.unwrap().len(), 2);
}

/// An agent attached the same run by itself: its task wakes the thread, and a second one would
/// wake it twice.
#[tokio::test(flavor = "current_thread")]
async fn a_run_the_thread_follows_already_gets_no_second_task() {
    let db = TempDb::new("orbit-agent-known");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    engine
        .remote_task(remote(
            "manual",
            "delegated_task.remote.request",
            json!({
                "parentRunId": "run:t1:1", "parentNodeId": "node:run:t1:1:root", "task": "x",
                "driver": "remote", "modelSelection": {"instanceId": "claudeAgent", "model": "m"},
                "remoteChild": {"environmentId": "env-task", "threadId": "agent", "label": "B",
                    "runId": "run:agent:1"},
            }),
        ))
        .await
        .unwrap();
    let sync = owned(&engine, 1, 1).await;
    let task = attach(&engine, &sync, &turn("agent", "run:agent:1")).await;
    assert_eq!(task.as_deref(), Some("node:delegated-task:manual"));
    let other = attach(&engine, &sync, &turn("agent", "run:agent:2")).await;
    assert_ne!(other, task);
    assert_eq!(engine.subagent_rows("t1").await.unwrap().len(), 2);
}

/// Conn's own wakes skip such a thread, so it must not promise one.
#[tokio::test(flavor = "current_thread")]
async fn an_archived_or_settled_owner_gets_no_orbit_agent() {
    for kind in ["thread.archive", "thread.settle"] {
        let db = TempDb::new(&format!("orbit-agent-{}", kind.replace('.', "-")));
        let (engine, _) = open(&db);
        dispatch(&engine, create("t1", "c1")).await;
        dispatch(&engine, message("t1", "c2", "hello")).await;
        run_to_end(&engine, "t1", "run:t1:1").await;
        let sync = owned(&engine, 1, 1).await;
        on_thread(&engine, kind, "over", json!({})).await;
        assert_eq!(
            attach(&engine, &sync, &turn("agent", "run:agent:1")).await,
            None,
            "{kind}"
        );
        assert!(engine.subagent_rows("t1").await.unwrap().is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_removed_task_releases_its_agents_without_a_stop_or_a_wake() {
    for removal in [OrbitTaskChange::Unbound, OrbitTaskChange::Cancelled] {
        let db = TempDb::new(&format!("orbit-agent-release-{removal:?}"));
        let (engine, _) = open(&db);
        dispatch(&engine, create("t1", "c1")).await;
        let mut thread = engine
            .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
            .await
            .unwrap();
        next(&mut thread).await;
        dispatch(&engine, message("t1", "c2", "hang")).await;
        until_provider_turn(&mut thread).await;

        let mine = owned(&engine, 1, 5).await;
        let other = owned(&engine, 12, 6).await;
        let done = attach(&engine, &mine, &turn("agent", "run:agent:1"))
            .await
            .unwrap();
        let open_turn = attach(&engine, &mine, &turn("reviewer", "run:reviewer:1"))
            .await
            .unwrap();
        let kept = attach(&engine, &other, &turn("elsewhere", "run:elsewhere:1"))
            .await
            .unwrap();
        // The finished turn's wake waits behind the running turn, and so does a question.
        ends(&engine, "done", &done, "Summary that comes too late").await;
        engine
            .remote_task(remote(
                "asks",
                "delegated_task.remote.pending",
                json!({"taskId": open_turn, "request": {"requestId": "q1", "kind": "user-input"}}),
            ))
            .await
            .unwrap();
        // A follow-up the thread sent the agent belongs to the task too.
        engine
            .remote_task(remote(
                "follow-up",
                "delegated_task.remote.request",
                json!({
                    "parentRunId": "run:t1:1", "parentNodeId": "node:run:t1:1:root", "task": "more",
                    "driver": "remote", "modelSelection": {"instanceId": "remote", "model": "remote"},
                    "remoteChild": {"environmentId": "env-task", "threadId": "agent", "label": "B",
                        "runId": "run:agent:2"},
                }),
            ))
            .await
            .unwrap();
        let waiting = |p: &Value| {
            p["runs"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|run| run["status"] == "queued")
                .count()
        };
        assert_eq!(waiting(&projection(&engine, "t1").await), 2);

        // A late removal from before the thread had these turns releases nothing.
        apply(&engine, change(1, 4, LATER, removal.clone())).await;
        assert_eq!(engine.open_remote_tasks(10).await.unwrap().len(), 3);

        apply(&engine, change(1, 7, AT, removal.clone())).await;
        for id in [open_turn.as_str(), "node:delegated-task:follow-up"] {
            let row = subagent(&engine, id).await;
            assert_eq!(row["status"], "interrupted", "{row}");
            assert_eq!(row["completionDelivery"]["state"], "disposed");
            assert_eq!(
                row["remoteChild"]["stoppedThere"], true,
                "nothing is owed there"
            );
            assert!(row["detachedAt"].is_string());
        }
        assert_eq!(subagent(&engine, &done).await["status"], "completed");
        // Only the other task's agent is followed, and no wake is left.
        assert_eq!(
            engine.open_remote_tasks(10).await.unwrap(),
            [("t1".to_owned(), kept.clone())]
        );
        assert_eq!(waiting(&projection(&engine, "t1").await), 0);

        // The same turn is not followed again, whoever delivers it; a later one is.
        assert_eq!(
            attach(&engine, &mine, &turn("reviewer", "run:reviewer:1")).await,
            None
        );
        let again = owned(&engine, 1, 8).await;
        assert_eq!(
            attach(&engine, &again, &turn("reviewer", "run:reviewer:1")).await,
            None
        );
        assert!(
            attach(&engine, &again, &turn("reviewer", "run:reviewer:2"))
                .await
                .is_some()
        );
        apply(&engine, change(1, 9, AT, removal)).await;

        // A Stop here no longer reaches the task's threads.
        on_thread(
            &engine,
            "thread.stop",
            "stop",
            json!({"stopDelegatedTasks": true}),
        )
        .await;
        let owed = engine.open_remote_tasks(10).await.unwrap();
        assert_eq!(owed, [("t1".to_owned(), kept)]);
    }
}

/// A Stop ends the turn that runs and stops its thread there. A turn that ended before owes
/// nothing: the same thread can run the Hub's next turn, or sleep.
#[tokio::test(flavor = "current_thread")]
async fn a_stop_reaches_only_the_running_orbit_agent_turn() {
    let db = TempDb::new("orbit-agent-stop");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    dispatch(&engine, message("t1", "c2", "hello")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    let sync = owned(&engine, 1, 1).await;
    let done = attach(&engine, &sync, &turn("agent", "run:agent:1"))
        .await
        .unwrap();
    ends(&engine, "done", &done, "First").await;
    run_to_end(&engine, "t1", "run:t1:2").await;
    let running = attach(&engine, &sync, &turn("agent", "run:agent:2"))
        .await
        .unwrap();
    on_thread(
        &engine,
        "thread.stop",
        "stop",
        json!({"stopDelegatedTasks": true}),
    )
    .await;
    assert_eq!(subagent(&engine, &running).await["status"], "interrupted");
    assert_eq!(
        engine.open_remote_tasks(10).await.unwrap(),
        [("t1".to_owned(), running)],
        "its follower stops it there"
    );
}

/// The thread attached the agent itself before Orbit named the run. That row is the task's from
/// then on, so it goes with the task, and nothing else of the thread does.
#[tokio::test(flavor = "current_thread")]
async fn a_reused_row_is_released_with_the_task() {
    for removal in [OrbitTaskChange::Unbound, OrbitTaskChange::Cancelled] {
        let db = TempDb::new(&format!("orbit-agent-reused-{removal:?}"));
        let (engine, _) = open(&db);
        dispatch(&engine, create("t1", "c1")).await;
        dispatch(&engine, message("t1", "c2", "hang")).await;
        for (id, environment, agent) in [
            ("manual", "env-task", "agent"),
            ("same-machine", "env-task", "helper"),
            ("elsewhere", "env-other", "agent"),
        ] {
            engine
                .remote_task(remote(
                    id,
                    "delegated_task.remote.request",
                    json!({
                        "parentRunId": "run:t1:1", "parentNodeId": "node:run:t1:1:root", "task": "x",
                        "driver": "remote", "modelSelection": {"instanceId": "claudeAgent", "model": "m"},
                        "remoteChild": {"environmentId": environment, "threadId": agent, "label": "B",
                            "runId": "run:agent:1"},
                        "completionWake": "always",
                    }),
                ))
                .await
                .unwrap();
        }
        let sync = owned(&engine, 1, 1).await;
        let manual = "node:delegated-task:manual";
        for _ in 0..2 {
            let task = attach(&engine, &sync, &turn("agent", "run:agent:1")).await;
            assert_eq!(task.as_deref(), Some(manual));
        }
        engine
            .remote_task(remote(
                "asks",
                "delegated_task.remote.pending",
                json!({"taskId": manual, "request": {"requestId": "q1", "kind": "user-input"}}),
            ))
            .await
            .unwrap();
        apply(&engine, change(1, 2, AT, removal)).await;

        let row = subagent(&engine, manual).await;
        assert_eq!(row["status"], "interrupted", "{row}");
        assert_eq!(row["remoteChild"]["stoppedThere"], true);
        assert_eq!(engine.subagent_rows("t1").await.unwrap().len(), 3);
        let open: Vec<String> = engine
            .open_remote_tasks(10)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, task)| task)
            .collect();
        assert_eq!(
            open,
            [
                "node:delegated-task:same-machine",
                "node:delegated-task:elsewhere"
            ]
        );
        let p = projection(&engine, "t1").await;
        assert!(
            p["runs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|run| run["status"] != "queued"),
            "no wake is left: {}",
            p["runs"]
        );
    }
}

/// A merge ends what still runs, but a result that waits behind the owner's turn is told: the
/// thread owned the task when its agent said it.
#[tokio::test(flavor = "current_thread")]
async fn a_merged_task_keeps_the_results_that_wait_and_ends_the_rest() {
    let db = TempDb::new("orbit-agent-merged");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;
    let sync = owned(&engine, 1, 1).await;
    let done = attach(&engine, &sync, &turn("agent", "run:agent:1"))
        .await
        .unwrap();
    let running = attach(&engine, &sync, &turn("agent", "run:agent:2"))
        .await
        .unwrap();
    ends(&engine, "done", &done, "The last word").await;
    apply(&engine, change(1, 2, AT, OrbitTaskChange::Ended)).await;
    assert_eq!(subagent(&engine, &running).await["status"], "interrupted");
    assert_eq!(subagent(&engine, &done).await["status"], "completed");
    assert!(engine.open_remote_tasks(10).await.unwrap().is_empty());
    assert_eq!(told(&engine, "The last word").await, 1);
    let p = projection(&engine, "t1").await;
    let queued = p["runs"].as_array().unwrap().iter();
    assert_eq!(queued.filter(|run| run["status"] == "queued").count(), 1);
}

/// A run queued behind the one that goes on is recorded while the owner is idle, as the Orbit
/// task's, so it goes with the task too.
#[tokio::test(flavor = "current_thread")]
async fn a_run_beside_an_open_orbit_turn_is_the_tasks_too() {
    let db = TempDb::new("orbit-agent-beside");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    dispatch(&engine, message("t1", "c2", "hello")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    let sync = owned(&engine, 1, 1).await;
    let request = |id: &str, agent: &str| {
        remote(
            id,
            "delegated_task.remote.request",
            json!({
                "parentRunId": "run:t1:1", "parentNodeId": "node:run:t1:1:root", "task": "more",
                "driver": "remote", "modelSelection": {"instanceId": "remote", "model": "remote"},
                "remoteChild": {"environmentId": "env-task", "threadId": agent, "label": "B",
                    "runId": "run:agent:2"},
            }),
        )
    };
    attach(&engine, &sync, &turn("agent", "run:agent:1"))
        .await
        .unwrap();
    engine
        .remote_task(request("queued", "agent"))
        .await
        .unwrap();
    assert!(
        engine
            .remote_task(request("other", "helper"))
            .await
            .is_err(),
        "an idle thread still starts no other remote task"
    );
    assert_eq!(engine.open_remote_tasks(10).await.unwrap().len(), 2);
    apply(&engine, change(1, 2, AT, OrbitTaskChange::Unbound)).await;
    assert!(engine.open_remote_tasks(10).await.unwrap().is_empty());
}

/// A thread that never ran has no run to show the turn under. It gets the turn all the same, and
/// the turn's end starts its first run, or a wake that comes first does.
#[tokio::test(flavor = "current_thread")]
async fn a_thread_without_a_run_takes_an_orbit_agent_turn() {
    for woken in [false, true] {
        let db = TempDb::new(&format!("orbit-agent-no-run-{woken}"));
        let (engine, _) = open(&db);
        dispatch(&engine, create("t1", "c1")).await;
        let sync = owned(&engine, 1, 1).await;
        let task = attach(&engine, &sync, &turn("agent", "run:agent:1"))
            .await
            .unwrap();
        let again = attach(&engine, &sync, &turn("agent", "run:agent:1")).await;
        assert_eq!(again.as_ref(), Some(&task));
        let p = projection(&engine, "t1").await;
        assert!(p["runs"].as_array().unwrap().is_empty());
        let row = subagent(&engine, &task).await;
        assert!(row["runId"].is_null());
        assert_eq!(
            (row["status"].as_str(), row["completionWake"].as_str()),
            (Some("running"), Some("always"))
        );
        assert_eq!(engine.open_remote_tasks(10).await.unwrap().len(), 1);
        let mut run = 1;
        if woken {
            post(&engine, &sync, "check:1").await.unwrap();
            run_to_end(&engine, "t1", "run:t1:1").await;
            run = 2;
        }
        ends(&engine, "done", &task, "The first summary").await;
        run_to_end(&engine, "t1", &format!("run:t1:{run}")).await;
        assert_eq!(told(&engine, "The first summary").await, 1);
        assert_eq!(subagent(&engine, &task).await["status"], "completed");
    }
    // It goes with the task as any other.
    let db = TempDb::new("orbit-agent-no-run-released");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    let sync = owned(&engine, 1, 1).await;
    attach(&engine, &sync, &turn("agent", "run:agent:1"))
        .await
        .unwrap();
    apply(&engine, change(1, 2, AT, OrbitTaskChange::Cancelled)).await;
    assert!(engine.open_remote_tasks(10).await.unwrap().is_empty());
}

/// A result ends the turn in one write, and adds it first where the thread never had it. It is
/// no way around the ownership, and the first result stands.
#[tokio::test(flavor = "current_thread")]
async fn a_result_the_hub_brings_ends_the_turn_once() {
    let db = TempDb::new("orbit-agent-result");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    dispatch(&engine, message("t1", "c2", "hello")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    let sync = owned(&engine, 1, 1).await;
    let brings = async |sync: &OrbitTaskSync, run: &str, text: &str, attach: bool| {
        let result = OrbitResult {
            status: "completed".into(),
            text: text.into(),
            attach,
        };
        engine
            .attach_orbit_agent("t1", sync, &turn("agent", run), "Task copy", Some(&result))
            .await
            .unwrap()
    };
    assert_eq!(brings(&sync, "run:agent:1", "Unasked", false).await, None);
    let task = brings(&sync, "run:agent:1", "The result", true)
        .await
        .unwrap();
    run_to_end(&engine, "t1", "run:t1:2").await;
    brings(&sync, "run:agent:1", "Another result", true).await;
    let row = subagent(&engine, &task).await;
    assert_eq!(row["result"], "The result");
    assert_eq!(row["remoteChild"]["stoppedThere"], true);
    assert_eq!(told(&engine, "The result").await, 1);
    assert_eq!(told(&engine, "Another result").await, 0);
    assert!(engine.open_remote_tasks(10).await.unwrap().is_empty());

    apply(&engine, change(1, 2, AT, OrbitTaskChange::Unbound)).await;
    assert_eq!(brings(&sync, "run:agent:2", "Too late", true).await, None);
    assert_eq!(engine.subagent_rows("t1").await.unwrap().len(), 1);
}
