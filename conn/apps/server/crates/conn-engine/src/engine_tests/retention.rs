//! Bounded writes at the source and the turn store's expiry boundary across migrations: host
//! syncs that saw nothing new write no event, and a thread that expired in `turns-v3.sqlite`
//! imports only what came after its boundary.
use super::*;
use std::collections::HashMap;

const T0: u64 = 1_797_500_000_000;
const DAY: u64 = 86_400_000;

async fn synced_events(engine: &SqliteEngine) -> usize {
    engine
        .stored_events(0, 10_000)
        .await
        .unwrap()
        .iter()
        .filter(|e| e["event"]["type"] == "thread.pull-request-synced")
        .count()
}

async fn has_receipt(engine: &SqliteEngine, command_id: &'static str) -> bool {
    engine
        .inner()
        .db(move |store| store.receipt(command_id))
        .await
        .unwrap()
        .is_some()
}

/// A link sync or a branch lookup that read what the thread already holds answers from its
/// receipt and writes no event; a material change still writes one, and a user's own link,
/// even of a pull request already linked, still records its event.
#[tokio::test(flavor = "current_thread")]
async fn retention_pr_sync_repeated_identical_syncs_write_once() {
    let db = TempDb::new("retention-pr-sync");
    let (engine, _) = open(&db);
    let mut thread = create("t1", "c1");
    thread["branch"] = json!("fix");
    dispatch(&engine, thread).await;
    let link = |id: &str| {
        json!({"type": "thread.pull-request.link", "commandId": id, "threadId": "t1",
            "host": "github.com", "repository": "o/r", "number": 14,
            "url": "https://github.com/o/r/pull/14", "source": "manual"})
    };
    dispatch(&engine, link("l1")).await;
    let snapshot = json!({"state": "open", "title": "Fix the chip", "headBranch": "fix",
        "baseBranch": "main", "isDraft": false, "updatedAt": "2026-11-19T08:00:00Z",
        "syncedAt": "2026-11-19T09:00:00.000Z", "closedAt": null, "mergedAt": null,
        "checksState": "failing", "reviewDecision": "review-required"});
    let link_sync = |id: &str, snapshot: &Value| {
        json!({"type": "thread.pull-request-link.sync", "commandId": id, "threadId": "t1",
            "host": "github.com", "repository": "o/r", "number": 14, "snapshot": snapshot,
            "stack": null})
    };
    dispatch(&engine, link_sync("s1", &snapshot)).await;
    let once = synced_events(&engine).await;
    dispatch(&engine, link_sync("s2", &snapshot)).await;
    assert_eq!(
        synced_events(&engine).await,
        once,
        "an identical read writes nothing"
    );
    assert!(has_receipt(&engine, "s2").await, "it still has its receipt");
    let mut changed = snapshot.clone();
    changed["checksState"] = json!("passing");
    dispatch(&engine, link_sync("s3", &changed)).await;
    assert_eq!(
        synced_events(&engine).await,
        once + 1,
        "a change writes one"
    );
    let thread = projection(&engine, "t1").await["thread"].clone();
    assert_eq!(thread["pullRequests"][0]["snapshot"], changed);

    let shell = engine.shell_snapshot().await.unwrap();
    let branch_pr = json!({"projectId": project_id(), "repository": "o/r", "number": 14,
        "url": "https://github.com/o/r/pull/14"});
    let branch_sync = |id: &str, expected_pr: Value| {
        json!({"type": "thread.pull-request.sync", "commandId": id, "threadId": "t1",
            "projectId": project_id(), "snapshotSequence": shell["snapshotSequence"],
            "expected": {"workspaceRoot": ROOT, "branch": "fix", "worktreePath": null,
                "linkedPullRequest": null, "branchPullRequest": expected_pr},
            "branchPullRequest": branch_pr})
    };
    dispatch(&engine, branch_sync("b1", Value::Null)).await;
    let found = synced_events(&engine).await;
    assert_eq!(found, once + 2);
    dispatch(&engine, branch_sync("b2", branch_pr.clone())).await;
    assert_eq!(
        synced_events(&engine).await,
        found,
        "the same lookup again writes nothing"
    );
    assert!(has_receipt(&engine, "b2").await);
    assert_eq!(
        projection(&engine, "t1").await["thread"]["branchPullRequest"],
        branch_pr
    );

    dispatch(&engine, link("l2")).await;
    assert_eq!(
        synced_events(&engine).await,
        found + 1,
        "an explicit link keeps its event"
    );
}

/// A watch sync whose watch state is unchanged writes no `thread.pull-request-synced`, and its
/// wake still reaches the thread.
#[tokio::test(flavor = "current_thread")]
async fn retention_pr_sync_unchanged_watch_still_wakes() {
    let db = TempDb::new("retention-pr-watch");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    dispatch(
        &engine,
        json!({"type": "thread.pull-request.watch", "commandId": "w1", "threadId": "t1",
            "host": "github.com", "repository": "o/r", "number": 7, "watching": true,
            "link": {"url": "https://github.com/o/r/pull/7", "source": "agent"}}),
    )
    .await;
    let link = projection(&engine, "t1").await["thread"]["pullRequests"][0].clone();
    let before = synced_events(&engine).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    engine
        .sync_pull_request_watch(json!({"commandId": "s-same", "threadId": "t1",
            "host": "github.com", "repository": "o/r", "number": 7,
            "startedAt": link["watch"]["startedAt"], "watch": link["watch"],
            "wake": {"text": "Update on pull request #7", "messageId": "message:pr-watch:same",
                "notification": {"source": {"kind": "monitor"}, "outcome": "failed",
                    "summary": "#7: checks failed"}}}))
        .await
        .unwrap();
    until_run_ends(&mut thread).await;
    assert_eq!(
        synced_events(&engine).await,
        before,
        "nothing about the watch changed"
    );
    let p = projection(&engine, "t1").await;
    assert!(
        p["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "message:pr-watch:same"),
        "the wake was delivered"
    );
}

fn open_at(db: &TempDb, clock: &Arc<crate::ManualClock>) -> SqliteEngine {
    let mut config = EngineConfig::new(db.path());
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![Arc::new(FakeProvider::new("claudeAgent"))];
    config.clock = clock.clone();
    SqliteEngine::open(config).unwrap()
}

fn sweep(store: &crate::TurnStore, db: &TempDb, now_ms: u64) -> crate::RetentionReport {
    crate::run_retention_sweep(store, Some(&db.path()), now_ms as i64, 14, u64::MAX).unwrap()
}

fn turn_text(turn: &conn_proto::Turn) -> String {
    turn.items
        .iter()
        .map(|item| item.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn effects_settled(engine: &SqliteEngine) {
    for _ in 0..500 {
        let open: i64 = engine
            .inner()
            .db(|store| {
                store
                    .raw()
                    .query_row(
                        "SELECT COUNT(*) FROM effect_outbox WHERE status IN ('pending', 'running')",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap()
            })
            .await;
        if open == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("effects did not settle");
}

/// Stops the engine and waits until its last task let the store go, as an offline conversion
/// needs: a connection that closes later removes the WAL by its path, also a new file's.
async fn close(engine: SqliteEngine) {
    let old = Arc::downgrade(engine.inner());
    engine.shutdown().await;
    drop(engine);
    old_tasks_end(old).await;
}

pub(super) async fn settle(engine: &SqliteEngine, thread: &str, command: &str) {
    dispatch(
        engine,
        json!({"type": "thread.settle", "commandId": command, "threadId": thread}),
    )
    .await;
    effects_settled(engine).await;
}

pub(super) async fn unsettle(engine: &SqliteEngine, thread: &str, command: &str) {
    dispatch(
        engine,
        json!({"type": "thread.unsettle", "commandId": command, "threadId": thread,
            "reason": "user"}),
    )
    .await;
}

/// An empty legacy shell expires in the turn store, which records a confirmed boundary once.
/// Its first message arrives after that and a second migration imports exactly that turn, with
/// its text and its receipt at its own time; a second sweep and a third migration change
/// nothing.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_empty_shell_imports_its_first_turn_after_expiry() {
    let db = TempDb::new("retention-empty-shell");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    dispatch(&engine, create("t1", "create")).await;
    settle(&engine, "t1", "settle").await;
    let turns = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    turns.migrate_from_v2_sqlite(&db.path()).unwrap();
    assert!(turns.read_turns_after("t1", None).unwrap().is_empty());

    let report = sweep(&turns, &db, T0 + 20 * DAY);
    assert_eq!(report.threads_stubbed, 1);
    assert_eq!(
        turns.get_thread("t1").unwrap().unwrap().status,
        "pruned_stub"
    );

    clock.advance(Duration::from_millis(20 * DAY + 60_000));
    unsettle(&engine, "t1", "unsettle").await;
    dispatch(&engine, message("t1", "first", "first after expiry")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    turns.migrate_from_v2_sqlite(&db.path()).unwrap();

    let imported = turns.read_turns_after("t1", None).unwrap();
    assert_eq!(imported.len(), 1, "{imported:?}");
    assert_eq!(imported[0].turn_idx, 0);
    assert!(turn_text(&imported[0]).contains("first after expiry"));
    assert_eq!(turns.get_thread("t1").unwrap().unwrap().status, "idle");
    assert_eq!(turns.thread_generation("t1").unwrap(), 2);
    let receipt = turns.get_receipt("first").unwrap().expect("receipt");
    assert!(
        receipt.created_at_ms >= (T0 + 20 * DAY) as i64,
        "{receipt:?}"
    );

    assert_eq!(
        sweep(&turns, &db, T0 + 20 * DAY + 120_000).threads_stubbed,
        0
    );
    turns.migrate_from_v2_sqlite(&db.path()).unwrap();
    assert_eq!(turns.read_turns_after("t1", None).unwrap().len(), 1);
}

/// A thread with history expires in the turn store while its legacy rows were never cleaned.
/// A later migration takes only the turn that started after the stub, after the expired ones,
/// in the stub's generation; the expired history does not come back.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_unconfirmed_expiry_revives_no_old_history() {
    let db = TempDb::new("retention-unconfirmed");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    dispatch(&engine, create("t2", "create")).await;
    dispatch(&engine, message("t2", "old", "old words")).await;
    run_to_end(&engine, "t2", "run:t2:1").await;
    settle(&engine, "t2", "settle").await;
    let turns = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    turns.migrate_from_v2_sqlite(&db.path()).unwrap();
    assert_eq!(turns.read_turns_after("t2", None).unwrap().len(), 1);
    assert_eq!(sweep(&turns, &db, T0 + 20 * DAY).threads_stubbed, 1);

    clock.advance(Duration::from_millis(20 * DAY + 60_000));
    unsettle(&engine, "t2", "unsettle").await;
    dispatch(&engine, message("t2", "new", "new words")).await;
    run_to_end(&engine, "t2", "run:t2:2").await;
    turns.migrate_from_v2_sqlite(&db.path()).unwrap();

    let imported = turns.read_turns_after("t2", None).unwrap();
    assert_eq!(imported.len(), 1, "{imported:?}");
    assert_eq!(imported[0].turn_idx, 1, "after the expired turn");
    let text = turn_text(&imported[0]);
    assert!(
        text.contains("new words") && !text.contains("old words"),
        "{text}"
    );
    assert_eq!(turns.thread_generation("t2").unwrap(), 2);
}

/// A client subscribed while its settled thread expires gets the server's thread as a fresh
/// snapshot, not a bare `thread.created` it would ignore while keeping the deleted timeline.
/// The snapshot equals a new subscriber's, and a reconnect at its sequence takes the fast path
/// with nothing stale.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_cleanup_replaces_a_live_subscribers_thread() {
    let db = TempDb::new("retention-live-reset");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "m1", "hello")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    settle(&engine, "t1", "settle").await;
    let mut live = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    let before = next(&mut live).await;
    assert_eq!(before["projection"]["runs"].as_array().unwrap().len(), 1);

    clock.advance(Duration::from_millis(20 * DAY));
    let report = engine.maintenance_sweep(14).await.unwrap();
    assert_eq!(report.threads_cleaned, 1, "{report:?}");
    let reset = next(&mut live).await;
    assert_eq!(reset["kind"], "snapshot", "{reset}");
    assert!(reset["projection"]["runs"].as_array().unwrap().is_empty());

    let mut fresh = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    let fresh = next(&mut fresh).await;
    assert_eq!(reset["snapshotSequence"], fresh["snapshotSequence"]);
    assert_eq!(reset["projection"], fresh["projection"]);

    let mut resumed = engine
        .subscribe_thread(
            from_json(
                json!({"threadId": "t1", "changesAfterSequence": reset["snapshotSequence"],
                "requestCompletionMarker": true}),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(next(&mut resumed).await["kind"], "synchronized");
}

/// A client of a deleted thread resumes with a short replay that ends in `thread.deleted`,
/// even after the sweep pruned a stranded event of another thread and moved the store's
/// prune mark past its cursor.
#[tokio::test(flavor = "current_thread")]
async fn retention_revisit_keeps_a_short_deletion_replay_of_another_thread() {
    let db = TempDb::new("retention-deleted-replay");
    let (engine, _) = open(&db);
    dispatch(&engine, create("a", "c1")).await;
    dispatch(&engine, create("b", "c2")).await;
    let item = |output: &str| json!({"id": "i1", "type": "command_execution", "status": "completed", "output": output});
    let write = |payload: Value| {
        engine.inner().db(move |store| {
            let mut tx = store.tx()?;
            tx.append(crate::store::Draft::new("a", "turn-item.updated", payload))?;
            tx.commit(None)
        })
    };
    write(item("v1")).await.unwrap();
    let cursor = engine.inner().db(|store| store.high_water()).await;
    write(item("v2")).await.unwrap();
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "d1", "threadId": "b"}),
    )
    .await;
    let pass = engine
        .inner()
        .db(|store| {
            let mut pass = crate::store::SupersededPass::default();
            while !pass.done {
                pass = pass.step(store, 0)?;
            }
            Ok::<_, String>(pass)
        })
        .await
        .unwrap();
    assert_eq!(pass.deleted, 1, "a's stranded row");
    let mark = engine
        .inner()
        .db(|store| store.reader().events_pruned_through())
        .await
        .unwrap();
    assert!(mark > cursor, "the store-wide mark passed b's cursor");

    let mut stream = engine
        .subscribe_thread(from_json(json!({"threadId": "b", "afterSequence": cursor})).unwrap())
        .await
        .expect("a valid cursor of a deleted thread replays");
    let mut types = vec![];
    while types.last().map(String::as_str) != Some("thread.deleted") {
        let item = next(&mut stream).await;
        assert_eq!(item["kind"], "event", "{item}");
        types.push(item["event"]["type"].as_str().unwrap().to_owned());
        assert!(types.len() < 8, "{types:?}");
    }
}

/// Engine-made records keep what they protect: a pinned thread, the source of a fork that is
/// still kept, and a thread with a held queue past the cutoff stay whole in `engine.sqlite`, in
/// the turn store and through offline compaction. Only the plain settled thread expires.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_protects_pinned_forked_and_held_threads() {
    let db = TempDb::new("retention-protected");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    for thread in ["plain", "pinned", "parent", "held"] {
        dispatch(&engine, create(thread, &format!("create-{thread}"))).await;
    }
    dispatch(&engine, message("parent", "m-parent", "fork me")).await;
    run_to_end(&engine, "parent", "run:parent:1").await;
    for thread in ["plain", "pinned", "parent", "held"] {
        settle(&engine, thread, &format!("settle-{thread}")).await;
    }
    dispatch(
        &engine,
        json!({"type": "thread.pin", "commandId": "pin", "threadId": "pinned", "orderKey": "a0"}),
    )
    .await;
    dispatch(
        &engine,
        json!({"type": "thread.fork", "commandId": "fork", "sourceThreadId": "parent",
            "targetThreadId": "child", "sourcePoint": {"type": "run", "runId": "run:parent:1"},
            "createdBy": "user", "creationSource": "web"}),
    )
    .await;
    engine
        .inner()
        .db(|store| {
            let mut tx = store.tx()?;
            tx.append(crate::store::Draft::new(
                "held",
                "run.created",
                json!({"id": "run:held:1", "threadId": "held", "status": "queued",
                    "ordinal": 1, "queueHeld": true}),
            ))?;
            tx.commit(None)
        })
        .await
        .unwrap();
    effects_settled(&engine).await;
    let turns = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    turns.migrate_from_v2_sqlite(&db.path()).unwrap();
    assert_eq!(turns.read_turns_after("parent", None).unwrap().len(), 1);

    clock.advance(Duration::from_millis(20 * DAY));
    let report = engine.maintenance_sweep(14).await.unwrap();
    assert_eq!(report.threads_cleaned, 1, "{report:?}");
    let cleaned: Vec<String> = engine
        .inner()
        .db(|store| {
            let mut stmt = store
                .raw()
                .prepare("SELECT thread_id FROM legacy_cleanup ORDER BY thread_id")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        })
        .await;
    assert_eq!(cleaned, ["plain"]);
    assert_eq!(
        projection(&engine, "parent").await["runs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        projection(&engine, "held").await["runs"][0]["status"],
        "queued"
    );

    let report = sweep(&turns, &db, T0 + 20 * DAY);
    let stubbed: Vec<&str> = report
        .stubbed_threads
        .iter()
        .map(|(id, _)| id.as_str())
        .collect();
    assert_eq!(stubbed, ["plain"]);
    assert_eq!(turns.read_turns_after("parent", None).unwrap().len(), 1);
    drop(turns);

    close(engine).await;
    let compacted = crate::compact_v2_storage(&db.0, 14, (T0 + 20 * DAY) as i64).unwrap();
    assert_eq!(compacted.threads_stubbed, 1, "{compacted:?}");
    assert_eq!(compacted.threads_kept_active, 4, "{compacted:?}");
    let turns = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    assert_eq!(turns.read_turns_after("parent", None).unwrap().len(), 1);
    for kept in ["pinned", "parent", "held", "child"] {
        assert_ne!(
            turns.get_thread(kept).unwrap().unwrap().status,
            "pruned_stub",
            "{kept}"
        );
    }
}

/// Reads a resumed stream up to its completion marker: the types of its events, and the
/// payload of the last one.
async fn resumed_events(engine: &SqliteEngine, input: Value) -> (Vec<String>, Value) {
    let mut stream = engine
        .subscribe_thread(from_json(input).unwrap())
        .await
        .expect("a valid cursor resumes");
    let mut types = vec![];
    let mut last = Value::Null;
    loop {
        let item = next(&mut stream).await;
        if item["kind"] == "synchronized" {
            return (types, last);
        }
        assert_eq!(item["kind"], "event", "{item}");
        types.push(item["event"]["type"].as_str().unwrap().to_owned());
        last = item["event"]["payload"].clone();
    }
}

/// A client that went away before its settled thread was cleaned, and then deleted, resumes
/// with the changes that end in `thread.deleted`: a deleted thread has no snapshot to be reset
/// to. A cursor at or past the deletion is still refused.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_deletion_after_cleanup_reaches_an_older_cursor() {
    let db = TempDb::new("retention-clean-delete");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "m1", "hello")).await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    settle(&engine, "t1", "settle").await;
    let cursor = engine.inner().db(|store| store.high_water()).await;

    clock.advance(Duration::from_millis(20 * DAY));
    let report = engine.maintenance_sweep(14).await.unwrap();
    assert_eq!(report.threads_cleaned, 1, "{report:?}");
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "delete", "threadId": "t1"}),
    )
    .await;
    effects_settled(&engine).await;
    let deleted = engine.inner().db(|store| store.high_water()).await;

    for resume in ["changesAfterSequence", "afterSequence"] {
        let (types, _) = resumed_events(
            &engine,
            json!({"threadId": "t1", resume: cursor, "requestCompletionMarker": true}),
        )
        .await;
        // Closing the deleted thread's session may store its row after the deletion.
        assert!(
            types.iter().any(|t| t == "thread.deleted"),
            "{resume}: {types:?}"
        );
    }
    dispatch(&engine, create("t2", "create-2")).await;
    let past = engine
        .subscribe_thread(
            from_json(json!({"threadId": "t1", "changesAfterSequence": deleted})).unwrap(),
        )
        .await;
    assert!(matches!(past, Err(EngineError::Rejected(_))));
}

/// Offline compaction keeps what a client that was away has to hear: a kept thread's newest pull
/// request state, though it writes no row and another thread wrote after it, and a deleted
/// thread's `thread.deleted`. Older syncs go, and an `afterSequence` resume from before them
/// gets a snapshot.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_compaction_keeps_sync_and_deletion_resumes() {
    let db = TempDb::new("retention-compact-resume");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    for thread in ["a", "b", "gone"] {
        dispatch(&engine, create(thread, &format!("create-{thread}"))).await;
    }
    dispatch(
        &engine,
        json!({"type": "thread.pull-request.link", "commandId": "link", "threadId": "a",
            "host": "github.com", "repository": "o/r", "number": 14,
            "url": "https://github.com/o/r/pull/14", "source": "manual"}),
    )
    .await;
    let cursor = engine.inner().db(|store| store.high_water()).await;
    let snapshot = |checks: &str| {
        json!({"state": "open", "title": "Fix the chip", "headBranch": "fix",
            "baseBranch": "main", "isDraft": false, "updatedAt": "2026-11-19T08:00:00Z",
            "syncedAt": "2026-11-19T09:00:00.000Z", "closedAt": null, "mergedAt": null,
            "checksState": checks, "reviewDecision": "review-required"})
    };
    for (id, checks) in [("s1", "failing"), ("s2", "passing")] {
        dispatch(
            &engine,
            json!({"type": "thread.pull-request-link.sync", "commandId": id, "threadId": "a",
                "host": "github.com", "repository": "o/r", "number": 14,
                "snapshot": snapshot(checks), "stack": null}),
        )
        .await;
    }
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "delete", "threadId": "gone"}),
    )
    .await;
    dispatch(
        &engine,
        json!({"type": "thread.metadata.update", "commandId": "rename", "threadId": "b",
            "title": "Written last"}),
    )
    .await;
    effects_settled(&engine).await;
    close(engine).await;
    crate::compact_v2_storage(&db.0, 14, T0 as i64).unwrap();

    let engine = open_at(&db, &clock);
    let (types, last) = resumed_events(
        &engine,
        json!({"threadId": "a", "changesAfterSequence": cursor, "requestCompletionMarker": true}),
    )
    .await;
    assert_eq!(types, ["thread.pull-request-synced"], "only the newest");
    assert_eq!(last["pullRequests"][0]["snapshot"], snapshot("passing"));
    assert_eq!(synced_events(&engine).await, 1);
    let mut replayed = engine
        .subscribe_thread(from_json(json!({"threadId": "a", "afterSequence": cursor})).unwrap())
        .await
        .unwrap();
    let item = next(&mut replayed).await;
    assert_eq!(item["kind"], "snapshot", "{item}");
    assert_eq!(
        item["projection"]["thread"]["pullRequests"][0]["snapshot"],
        snapshot("passing")
    );
    for resume in ["changesAfterSequence", "afterSequence"] {
        let (types, _) = resumed_events(
            &engine,
            json!({"threadId": "gone", resume: cursor, "requestCompletionMarker": true}),
        )
        .await;
        assert_eq!(types, ["thread.deleted"], "{resume}");
    }
}

/// The link's receipt expires; its own record outlives that, a compaction and a restart.
#[tokio::test(flavor = "current_thread")]
async fn retention_orbit_task_pull_request_stays_unlinked_after_its_receipt_expired() {
    use conn_source_control_core::registry::thread_keys::ThreadPullRequestKey;
    let db = TempDb::new("retention-orbit-pr");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    for thread in ["a", "b"] {
        dispatch(&engine, create(thread, &format!("create-{thread}"))).await;
    }
    let link = async |engine: &SqliteEngine, thread: &str, number: u64| {
        let key = ThreadPullRequestKey {
            host: "github.com".into(),
            repository: "o/r".into(),
            number,
        };
        let url = format!("https://github.com/o/r/pull/{number}");
        let sync = crate::OrbitTaskSync {
            task_id: 1,
            sequence: 1,
            updated_at: "2026-01-01T00:00:00Z".into(),
            change: crate::OrbitTaskChange::Ended,
            completes: None,
        };
        let linked = engine.link_orbit_pull_request(thread, &key, &url, &sync);
        assert!(linked.await.unwrap());
        let projection = engine.get_thread_projection(thread.into()).await.unwrap();
        projection["thread"]["pullRequests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|link| link["number"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(link(&engine, "a", 7).await, [7]);
    dispatch(
        &engine,
        json!({"type": "thread.pull-request.unlink", "commandId": "unlink", "threadId": "a",
            "host": "github.com", "repository": "o/r", "number": 7}),
    )
    .await;
    assert!(has_receipt(&engine, "unlink").await);
    effects_settled(&engine).await;
    close(engine).await;
    crate::compact_v2_storage(&db.0, 14, (T0 + 20 * DAY) as i64).unwrap();

    let engine = open_at(&db, &clock);
    assert!(!has_receipt(&engine, "unlink").await);
    assert!(link(&engine, "a", 7).await.is_empty());
    // Another pull request, and the same one on another thread, still link.
    assert_eq!(link(&engine, "a", 8).await, [8]);
    assert_eq!(link(&engine, "b", 7).await, [7]);
}

/// The wake's receipt expires; the record of its event outlives that, a compaction and a restart,
/// so a retry starts no second run and the completion keeps its first. It goes with the thread.
#[tokio::test(flavor = "current_thread")]
async fn retention_orbit_task_wake_stays_delivered_after_its_receipt_expired() {
    use crate::{OrbitSettleTarget, OrbitWakeOutcome};
    let db = TempDb::new("retention-orbit-wake");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    dispatch(&engine, create("t1", "c1")).await;
    let sync = crate::OrbitTaskSync {
        task_id: 1,
        sequence: 1,
        updated_at: "2026-01-01T00:00:00Z".into(),
        change: crate::OrbitTaskChange::Ended,
        completes: Some(crate::OrbitChainEnd {
            event_key: "m".into(),
            wake: true,
        }),
    };
    let completion = crate::OrbitCompletion {
        thread_id: "t1".into(),
        task_id: 1,
        event_key: "m".into(),
    };
    let id: &str = crate::orbit_wake_id("t1", 1, "m").leak();
    let post = async |engine: &SqliteEngine| {
        let synced = engine.sync_orbit_task("t1", sync.clone()).await.unwrap();
        assert!(!synced.unwrap().superseded);
        let mut wake = message("t1", id, "hello");
        wake["dispatchMode"] = json!({"type": "queue_after_active"});
        let wake = from_json(wake).unwrap();
        engine
            .post_orbit_wake(wake, &sync, "m", None)
            .await
            .unwrap()
    };
    let first = Some(OrbitSettleTarget::AfterRun("run:t1:1".into()));
    assert_eq!(post(&engine).await, OrbitWakeOutcome::Posted);
    run_to_end(&engine, "t1", "run:t1:1").await;
    effects_settled(&engine).await;
    assert!(has_receipt(&engine, id).await);
    close(engine).await;
    crate::compact_v2_storage(&db.0, 14, (T0 + 20 * DAY) as i64).unwrap();

    let engine = open_at(&db, &clock);
    assert!(!has_receipt(&engine, id).await);
    assert_eq!(post(&engine).await, OrbitWakeOutcome::AlreadyDelivered);
    let runs = projection(&engine, "t1").await["runs"].clone();
    assert_eq!(runs.as_array().unwrap().len(), 1);
    assert_eq!(
        engine.orbit_settle_target(&completion).await.unwrap(),
        first
    );

    let recorded = async |engine: &SqliteEngine| {
        let read = |store: &mut crate::store::Store| {
            let tx = store.tx().unwrap();
            let sql = "SELECT count(*) FROM orbit_task_wake_deliveries";
            let count = tx.sql().query_row(sql, [], |row| row.get::<_, i64>(0));
            tx.rollback();
            count.unwrap()
        };
        engine.inner().db(read).await
    };
    assert_eq!(recorded(&engine).await, 1);
    let delete = json!({"type": "thread.delete", "commandId": "gone", "threadId": "t1"});
    dispatch(&engine, delete).await;
    assert_eq!(recorded(&engine).await, 0);
}

/// Offline compaction keeps receipts by the sweep's rule, not by how many have a higher
/// sequence: beyond 100,000 newer ones, a held queue's old receipt still answers its retry
/// with no second run, and a fresh no-op on a quiet thread and a fresh refusal that answers 0
/// stay. An old receipt of finished work goes.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_compaction_keeps_a_held_runs_receipt_past_any_count() {
    let db = TempDb::new("retention-compact-receipts");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    dispatch(&engine, create("quiet", "create-quiet")).await;
    dispatch(&engine, create("t1", "create")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "first", "hang")).await;
    until_provider_turn(&mut thread).await;
    let answer = dispatch(&engine, message("t1", "later", "later")).await;
    dispatch(
        &engine,
        json!({"type": "thread.stop", "commandId": "stop", "threadId": "t1"}),
    )
    .await;
    until_run_ends(&mut thread).await;
    drop(thread);
    effects_settled(&engine).await;
    let held = projection(&engine, "t1").await["runs"][1].clone();
    assert_eq!(held["status"], "queued");
    assert_eq!(held["queueHeld"], true);

    clock.advance(Duration::from_millis(20 * DAY));
    // Nothing links this pull request: no event, and the answer is the thread's old sequence.
    dispatch(
        &engine,
        json!({"type": "thread.pull-request-link.sync", "commandId": "noop", "threadId": "quiet",
            "host": "github.com", "repository": "o/r", "number": 99, "stack": null,
            "snapshot": {"state": "open", "title": "Other", "headBranch": "x",
                "baseBranch": "main", "isDraft": false, "updatedAt": "2026-11-19T08:00:00Z",
                "syncedAt": "2026-11-19T09:00:00.000Z", "closedAt": null, "mergedAt": null,
                "checksState": "passing", "reviewDecision": "approved"}}),
    )
    .await;
    let now_ms = (T0 + 20 * DAY) as i64;
    engine
        .inner()
        .db(move |store| {
            store.record_refusal(
                &crate::store::ReceiptKey {
                    command_id: "refused",
                    command_type: "project.create",
                    owner: crate::store::ReceiptOwner::Project("p"),
                },
                "No.",
            )?;
            let high = store.high_water() as i64;
            store
                .raw()
                .execute(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100001)
                     INSERT INTO receipts
                       (command_id, command_type, sequence, owner_kind, owner_id, created_ms)
                     SELECT 'bulk-' || i, 'x', ?1, 'thread', 'quiet', ?2 FROM n",
                    rusqlite::params![high, now_ms],
                )
                .map_err(crate::store::err)
        })
        .await
        .unwrap();
    close(engine).await;
    crate::compact_v2_storage(&db.0, 14, now_ms).unwrap();

    let engine = open_at(&db, &clock);
    for kept in ["later", "noop", "refused", "bulk-1", "bulk-100001"] {
        assert!(has_receipt(&engine, kept).await, "{kept} stays");
    }
    assert!(!has_receipt(&engine, "create-quiet").await, "expired");
    let retried = dispatch(&engine, message("t1", "later", "later")).await;
    assert_eq!(retried, answer, "the retry gets the original answer");
    let runs = projection(&engine, "t1").await["runs"].clone();
    assert_eq!(runs.as_array().unwrap().len(), 2, "no second run: {runs}");
    assert_eq!(runs[1]["id"], held["id"]);
    assert_eq!(runs[1]["status"], "queued");
    assert_eq!(runs[1]["queueHeld"], true, "the queue is still held");
}

/// A thread deleted before any sweep loses its rows in an offline compaction, but not its run
/// ordinals: created again under its id, its next run and root node are new ones. Until then a
/// client that was away still gets the deletion.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_compaction_keeps_a_deleted_threads_run_ordinals() {
    let db = TempDb::new("retention-compact-recreate");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    dispatch(&engine, create("t1", "create")).await;
    dispatch(&engine, message("t1", "m1", "hello")).await;
    let first = run_to_end(&engine, "t1", "run:t1:1").await["runs"][0].clone();
    let cursor = engine.inner().db(|store| store.high_water()).await;
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "delete", "threadId": "t1"}),
    )
    .await;
    effects_settled(&engine).await;
    close(engine).await;
    crate::compact_v2_storage(&db.0, 14, T0 as i64).unwrap();

    let engine = open_at(&db, &clock);
    for resume in ["changesAfterSequence", "afterSequence"] {
        let (types, _) = resumed_events(
            &engine,
            json!({"threadId": "t1", resume: cursor, "requestCompletionMarker": true}),
        )
        .await;
        // Closing the deleted thread's session may store its row after the deletion.
        assert!(
            types.iter().any(|t| t == "thread.deleted"),
            "{resume}: {types:?}"
        );
    }
    dispatch(&engine, create("t1", "create-again")).await;
    dispatch(&engine, message("t1", "m2", "hello again")).await;
    let runs = run_to_end(&engine, "t1", "run:t1:2").await["runs"].clone();
    assert_eq!(runs.as_array().unwrap().len(), 1, "{runs}");
    assert_eq!(runs[0]["id"], "run:t1:2");
    assert!(first["rootNodeId"].is_string(), "{first}");
    assert_ne!(runs[0]["rootNodeId"], first["rootNodeId"]);
    let created: Vec<Value> = engine
        .stored_events(0, 10_000)
        .await
        .unwrap()
        .iter()
        .filter(|e| e["event"]["type"] == "run.created")
        .map(|e| e["event"]["payload"]["id"].clone())
        .collect();
    assert_eq!(created, ["run:t1:1", "run:t1:2"]);
}

/// An id that was deleted and created again keeps the proof of it when the replacement expires,
/// in the live sweep and in an offline compaction: the engine still answers that the id was
/// deleted, a guarded dispatch is still refused, and the kept event is nothing to clean again.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_expiry_keeps_the_proof_of_an_earlier_deletion() {
    for offline in [false, true] {
        let db = TempDb::new(&format!("retention-deleted-proof-{offline}"));
        let clock = Arc::new(crate::ManualClock::at(T0));
        let mut engine = open_at(&db, &clock);
        dispatch(&engine, create("t1", "create")).await;
        dispatch(
            &engine,
            json!({"type": "thread.delete", "commandId": "delete", "threadId": "t1"}),
        )
        .await;
        dispatch(&engine, create("t1", "create-again")).await;
        settle(&engine, "t1", "settle").await;
        clock.advance(Duration::from_millis(20 * DAY));
        if offline {
            close(engine).await;
            let report = crate::compact_v2_storage(&db.0, 14, (T0 + 20 * DAY) as i64).unwrap();
            assert_eq!(report.threads_stubbed, 1, "{report:?}");
            engine = open_at(&db, &clock);
        } else {
            let report = engine.maintenance_sweep(14).await.unwrap();
            assert_eq!(report.threads_cleaned, 1, "{report:?}");
        }
        let again = engine.maintenance_sweep(14).await.unwrap();
        assert_eq!(again.threads_cleaned, 0, "offline {offline}: {again:?}");
        assert!(
            engine.thread_ever_deleted("t1").await.unwrap(),
            "offline {offline}"
        );
        let refused = engine
            .dispatch_guarded(
                from_json(message("t1", "guarded", "hello")).unwrap(),
                crate::DispatchGuard {
                    project_id: project_id(),
                    rule: crate::GuardRule::ExclusiveStart,
                },
                None,
            )
            .await;
        match refused {
            Err(EngineError::Rejected(e)) => assert!(
                to_json(&e).to_string().contains("was deleted before"),
                "offline {offline}: {}",
                to_json(&e)
            ),
            other => panic!("offline {offline}: not refused: {other:?}"),
        }
    }
}

/// A stop owed to a linked environment lives in the parent's subagent row alone: the task ended
/// here, and no effect is left while the environment is offline. A quiet settled parent keeps
/// that row through the sweep and an offline compaction, so a restart still finds the task,
/// until the stop is acknowledged there. Then the parent expires like any other. Both kinds: a
/// task the stop interrupted, and a finished one whose thread there is owed a stop.
#[tokio::test(flavor = "current_thread")]
async fn retention_legacy_expiry_waits_for_a_stop_owed_to_a_linked_environment() {
    for finished in [false, true] {
        let db = TempDb::new(&format!("retention-remote-stop-{finished}"));
        let clock = Arc::new(crate::ManualClock::at(T0));
        let mut engine = open_at(&db, &clock);
        dispatch(&engine, create("t1", "create")).await;
        let mut thread = engine
            .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
            .await
            .unwrap();
        next(&mut thread).await;
        dispatch(&engine, message("t1", "m1", "hang")).await;
        until_provider_turn(&mut thread).await;
        drop(thread);
        engine
            .remote_task(remote(
                "request",
                "delegated_task.remote.request",
                json!({
                    "parentRunId": "run:t1:1", "parentNodeId": "node:run:t1:1:root", "task": "x",
                    "driver": "remote",
                    "modelSelection": {"instanceId": "claudeAgent", "model": "m"},
                    "remoteChild": {"environmentId": "env:b", "threadId": "thread:b", "label": "B"},
                }),
            ))
            .await
            .unwrap();
        let task = engine.open_remote_tasks(10).await.unwrap()[0].1.clone();
        let stop = |command: &str, delegated: bool| {
            json!({"type": "thread.stop", "commandId": command, "threadId": "t1",
                "stopDelegatedTasks": delegated})
        };
        if finished {
            // Its result wakes the idle parent once; the later stop finds the task finished.
            dispatch(&engine, stop("stop-run", false)).await;
            run_to_end(&engine, "t1", "run:t1:1").await;
            engine
                .remote_task(remote(
                    "complete",
                    "delegated_task.remote.complete",
                    json!({"taskId": task, "status": "completed", "result": "done there",
                        "stoppedThere": "ran-out"}),
                ))
                .await
                .unwrap();
            run_to_end(&engine, "t1", "run:t1:2").await;
        }
        dispatch(&engine, stop("stop", true)).await;
        let last = if finished { "run:t1:2" } else { "run:t1:1" };
        let row = run_to_end(&engine, "t1", last).await["subagents"][0].clone();
        if finished {
            assert_eq!(row["status"], "completed", "{row}");
            assert_eq!(row["remoteChild"]["stoppedThere"], false, "{row}");
        } else {
            assert_eq!(row["status"], "interrupted", "{row}");
        }
        settle(&engine, "t1", "settle").await;

        // The environment stays offline past the window.
        let owed = vec![("t1".to_owned(), task.clone())];
        clock.advance(Duration::from_millis(20 * DAY));
        let report = engine.maintenance_sweep(14).await.unwrap();
        assert_eq!(report.threads_cleaned, 0, "finished {finished}: {report:?}");
        assert_eq!(engine.open_remote_tasks(10).await.unwrap(), owed);
        close(engine).await;
        let report = crate::compact_v2_storage(&db.0, 14, (T0 + 20 * DAY) as i64).unwrap();
        assert_eq!(report.threads_stubbed, 0, "finished {finished}: {report:?}");
        engine = open_at(&db, &clock);
        assert_eq!(engine.open_remote_tasks(10).await.unwrap(), owed);

        // The link returns and the stop is acknowledged: nothing holds the parent any more.
        engine
            .remote_task(remote(
                "acknowledge",
                "delegated_task.remote.complete",
                json!({"taskId": task, "status": row["status"], "result": row["result"],
                    "stoppedThere": "stopped", "stopCount": row["remoteChild"]["stopCount"]}),
            ))
            .await
            .unwrap();
        assert!(engine.open_remote_tasks(10).await.unwrap().is_empty());
        clock.advance(Duration::from_millis(20 * DAY));
        let report = engine.maintenance_sweep(14).await.unwrap();
        assert_eq!(report.threads_cleaned, 1, "finished {finished}: {report:?}");
    }
}

fn evidence(
    store: &crate::TurnStore,
    db: &TempDb,
    now_ms: u64,
) -> HashMap<String, conn_provider::ThreadRetention> {
    crate::retention_evidence(Some(store), Some(&db.path()), now_ms as i64, 14)
        .unwrap()
        .unwrap()
        .threads
        .into_iter()
        .map(|t| (t.thread_id.clone(), t))
        .collect()
}

/// A stored conversation of `thread` under a provider instance.
async fn converse(engine: &SqliteEngine, thread: &'static str, instance: &'static str) {
    engine
        .inner()
        .db(move |store| {
            let mut tx = store.tx()?;
            tx.append(crate::store::Draft::new(
                thread,
                "provider-thread.updated",
                json!({"id": format!("pt-{thread}-{instance}"), "providerInstanceId": instance,
                    "nativeThreadRef": {"nativeId": format!("native-{thread}-{instance}")}}),
            ))?;
            tx.commit(None)
        })
        .await
        .unwrap();
}

/// The evidence providers clean by follows retention's own filters: recent, working, held,
/// drafting and pinned threads and all their ancestors are protected, a thread that is merely
/// quiet is kept, and only a thread whose history is gone from both stores is expired. It names
/// every conversation, also under an instance the thread has left.
#[tokio::test(flavor = "current_thread")]
async fn retention_evidence_follows_every_filter() {
    use conn_provider::RetentionState::{Deleted, Expired, Protected, Quiet};
    let db = TempDb::new("retention-evidence");
    let clock = Arc::new(crate::ManualClock::at(T0));
    let engine = open_at(&db, &clock);
    let old = [
        "plain", "pinned", "held", "draft", "root", "middle", "open", "gone", "above", "between",
        "aside",
    ];
    for thread in old {
        dispatch(&engine, create(thread, &format!("create-{thread}"))).await;
        converse(&engine, thread, "antigravity").await;
    }
    converse(&engine, "plain", "agyOther").await;
    // `middle` came from `root`; the recent `leaf` below comes from `middle`.
    let link = |child: &'static str, parent: &'static str| {
        engine.inner().db(move |store| {
            let mut tx = store.tx()?;
            let mut record = tx.thread(child)?.unwrap();
            record["lineage"]["parentThreadId"] = json!(parent);
            tx.append(crate::store::Draft::new(
                child,
                "thread.metadata-updated",
                record,
            ))?;
            tx.commit(None)
        })
    };
    link("middle", "root").await.unwrap();
    // `aside` is an old fork nobody settled: only quiet itself, it still protects what it
    // came from.
    link("between", "above").await.unwrap();
    link("aside", "between").await.unwrap();
    for thread in old {
        if !["open", "aside"].contains(&thread) {
            settle(&engine, thread, &format!("settle-{thread}")).await;
        }
    }
    dispatch(
        &engine,
        json!({"type": "thread.pin", "commandId": "pin", "threadId": "pinned", "orderKey": "a0"}),
    )
    .await;
    engine
        .inner()
        .db(|store| {
            let mut tx = store.tx()?;
            tx.append(crate::store::Draft::new(
                "held",
                "run.created",
                json!({"id": "run:held:1", "threadId": "held", "status": "queued",
                    "ordinal": 1, "queueHeld": true}),
            ))?;
            tx.commit(None)
        })
        .await
        .unwrap();
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "delete", "threadId": "gone"}),
    )
    .await;
    effects_settled(&engine).await;
    let turns = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    turns.migrate_from_v2_sqlite(&db.path()).unwrap();
    turns
        .write_active_draft(&crate::ActiveDraft {
            thread_id: "draft".into(),
            turn_idx: 0,
            turn_id: "turn".into(),
            epoch: 1,
            updated_at_ms: T0 as i64,
            turn: conn_proto::Turn {
                turn_idx: 0,
                turn_id: "turn".into(),
                thread_id: "draft".into(),
                status: conn_proto::TurnStatus::Running,
                created_at_ms: T0 as i64,
                completed_at_ms: None,
                items: vec![],
            },
        })
        .unwrap();

    clock.advance(Duration::from_millis(20 * DAY));
    let now = T0 + 20 * DAY;
    dispatch(&engine, create("leaf", "create-leaf")).await;
    link("leaf", "middle").await.unwrap();
    let before = evidence(&turns, &db, now);
    assert_eq!(before["plain"].state, Quiet, "its history is still there");
    assert_eq!(before["plain"].pruned_at_ms, None);

    engine.maintenance_sweep(14).await.unwrap();
    assert_eq!(
        evidence(&turns, &db, now)["plain"].state,
        Quiet,
        "one store still holds it"
    );
    sweep(&turns, &db, now);
    let found = evidence(&turns, &db, now);
    for (thread, state) in [
        ("plain", Expired),
        ("gone", Deleted),
        ("open", Quiet),
        ("aside", Quiet),
        ("between", Protected),
        ("above", Protected),
        ("pinned", Protected),
        ("held", Protected),
        ("draft", Protected),
        ("root", Protected),
        ("middle", Protected),
        ("leaf", Protected),
    ] {
        assert_eq!(found[thread].state, state, "{thread}");
    }
    let plain = &found["plain"];
    assert_eq!(
        plain.generation,
        turns.thread_generation("plain").unwrap(),
        "the stub's generation"
    );
    assert!(plain.generation > before["plain"].generation);
    assert_eq!(plain.pruned_at_ms, Some(now as i64));
    let named: Vec<_> = plain
        .conversations
        .iter()
        .map(|c| (c.provider_instance_id.as_str(), c.native_id.as_str()))
        .collect();
    assert_eq!(
        named,
        [
            ("agyOther", "native-plain-agyOther"),
            ("antigravity", "native-plain-antigravity")
        ]
    );
    assert_eq!(found["gone"].conversations.len(), 1);

    // Without a turn store a delete is still proven; nothing else is, whatever the other says.
    let alone = crate::retention_evidence(None, Some(&db.path()), now as i64, 14)
        .unwrap()
        .unwrap();
    assert_eq!(alone.threads.len(), found.len());
    for thread in &alone.threads {
        let gone = thread.thread_id == "gone";
        assert_eq!(thread.state, if gone { Deleted } else { Protected });
    }

    // An existing stub is still evidence on the next sweep; revived, it is protected again.
    sweep(&turns, &db, now);
    assert_eq!(evidence(&turns, &db, now)["plain"], *plain);
    unsettle(&engine, "plain", "revive").await;
    dispatch(&engine, message("plain", "m-plain", "back again")).await;
    run_to_end(&engine, "plain", "run:plain:1").await;
    assert_eq!(evidence(&turns, &db, now)["plain"].state, Protected);

    // No retention or no plausible clock: no evidence. An unreadable store: an error.
    let path = db.path();
    assert_eq!(
        crate::retention_evidence(Some(&turns), Some(&path), now as i64, 0).unwrap(),
        None
    );
    assert_eq!(
        crate::retention_evidence(Some(&turns), Some(&path), 5, 14).unwrap(),
        None
    );
    let broken = db.0.join("broken.sqlite");
    std::fs::write(&broken, b"synthetic bytes, no database").unwrap();
    assert!(crate::retention_evidence(Some(&turns), Some(&broken), now as i64, 14).is_err());
}

/// A thread's stub does not hold its ancestors: a settled child stubbed in an earlier sweep
/// lets its settled parent expire in the next one.
#[test]
fn retention_a_stubbed_child_releases_its_ancestor() {
    let db = TempDb::new("retention-stub-child");
    let turns = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    let now = (T0 + 40 * DAY) as i64;
    turns
        .upsert_thread(&crate::StoredThread::new("parent", "p", T0 as i64))
        .unwrap();
    let mut child = crate::StoredThread::new("child", "p", T0 as i64);
    child.meta_blob = json!({"lineage": {"parentThreadId": "parent"}})
        .to_string()
        .into_bytes();
    turns.upsert_thread(&child).unwrap();
    turns.stub_settled_thread("child", now, false).unwrap();
    let report = crate::run_retention_sweep(&turns, None, now, 14, u64::MAX).unwrap();
    assert_eq!(report.stubbed_threads, [("parent".to_owned(), 2)]);
}
