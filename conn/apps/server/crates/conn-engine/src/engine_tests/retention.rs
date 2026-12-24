//! Bounded writes at the source and the turn store's expiry boundary across migrations: host
//! syncs that saw nothing new write no event, and a thread that expired in `turns-v3.sqlite`
//! imports only what came after its boundary.
use super::*;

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
    let turns = crate::TurnStore::open(&db.0.join("turns-v3.sqlite")).unwrap();
    turns.migrate_from_v2_sqlite(&db.path()).unwrap();
    assert_eq!(turns.read_turns_after("t2", None).unwrap().len(), 1);
    assert_eq!(sweep(&turns, &db, T0 + 20 * DAY).threads_stubbed, 1);

    clock.advance(Duration::from_millis(20 * DAY + 60_000));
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
