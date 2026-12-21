use super::*;
use crate::{ThreadReadQuery, ThreadReadSelection, ThreadReadView};

fn seed_thread_with_runs(conn: &Connection, count: usize, tool_size: usize) {
    conn.execute_batch(
        "INSERT INTO threads (id, project_id, activity_at, thread)
         VALUES ('t', 'p', '2026-04-01T00:00:00.000Z', '{\"id\":\"t\",\"title\":\"Big\"}')",
    )
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let mut insert = tx
        .prepare("INSERT INTO entities VALUES ('t', ?1, ?2, ?3, ?3, ?4, ?5)")
        .unwrap();
    let output = "x".repeat(tool_size);
    let group = |n: i64| n / 50;
    for n in 0..i64::try_from(count).unwrap() {
        let number = group(n);
        let run_ordinal = number + 1;
        let prompt = n == 0 || group(n - 1) != number;
        let run = format!("run-{number:03}");
        let attempt = format!("{run}:attempt:1");
        let turn_id = format!("pt-{number:03}");
        let id = format!("item-{n:05}");
        let mut item = json!({
            "id": id,
            "threadId": "t",
            "ordinal": n,
            "runId": run,
            "status": "completed",
            "updatedAt": "2026-04-01T00:00:00.000Z",
        });
        if prompt {
            let run_body = json!({
                "id": run,
                "ordinal": run_ordinal,
                "status": "completed",
                "activeAttemptId": attempt,
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                "requestedAt": "2026-04-01T00:00:00.000Z",
                "startedAt": "2026-04-01T00:00:01.000Z",
                "completedAt": "2026-04-01T00:00:02.000Z",
            });
            insert
                .execute(params!["runs", run, n, run_ordinal, run_body.to_string()])
                .unwrap();
            let pt_body = json!({
                "id": turn_id,
                "runAttemptId": attempt,
                "ordinal": 1,
                "model": format!("model-{number:03}"),
            });
            insert
                .execute(params![
                    "providerTurns",
                    turn_id,
                    n,
                    None::<i64>,
                    pt_body.to_string()
                ])
                .unwrap();
        }
        if prompt || group(n + 1) != number || n == i64::try_from(count).unwrap() - 1 {
            let kind = if prompt {
                "user_message"
            } else {
                "assistant_message"
            };
            item["type"] = json!(kind);
            item["inputIntent"] = json!("turn_start");
            item["createdBy"] = json!(if prompt { "user" } else { "agent" });
            item["messageId"] = json!(id);
            item["text"] = json!(format!("message {n}"));
            let msg_body = json!({
                "id": id,
                "runId": run,
                "role": if prompt { "user" } else { "assistant" },
                "createdBy": if prompt { "user" } else { "agent" },
                "creationSource": "web",
                "text": format!("message {n}"),
                "createdAt": "2026-04-01T00:00:00.000Z",
            });
            insert
                .execute(params![
                    "messages",
                    id,
                    n,
                    None::<i64>,
                    msg_body.to_string()
                ])
                .unwrap();
        } else if n % 50 == 25 {
            item["type"] = json!("proposed_plan");
            item["markdown"] = json!(format!("plan {n}"));
        } else {
            item["type"] = json!("command_execution");
            item["input"] = json!("echo hi");
            item["output"] = json!(output);
        }
        insert
            .execute(params!["turnItems", id, n, n, item.to_string()])
            .unwrap();
    }
    drop(insert);
    tx.commit().unwrap();
}

/// Fail at the SQLite boundary if `thread_read` evaluates even one unselected `turnItems`,
/// `messages`, `runs`, or `providerTurns` body.
#[test]
fn thread_read_only_materializes_selected_keys_and_metadata() {
    let count = 5_000;
    let store = Store::open(Path::new(":memory:")).unwrap();
    seed_thread_with_runs(&store.conn, count, 512);
    store
        .conn
        .execute_batch(
            r#"
            INSERT INTO entities VALUES ('t', 'runtimeRequests', 'req-ask-ready', 6000, 6000, NULL,
                '{"id":"req-ask-ready","status":"pending","kind":"user_input"}');
            INSERT INTO entities VALUES ('t', 'runtimeRequests', 'req-ask-unready', 6001, 6001, NULL,
                '{"id":"req-ask-unready","status":"pending","kind":"user_input"}');
            INSERT INTO entities VALUES ('t', 'runtimeRequests', 'req-approval', 6002, 6002, NULL,
                '{"id":"req-approval","status":"pending","kind":"approval"}');
            INSERT INTO entities VALUES ('t', 'turnItems', 'item-question', 6003, 6003, 5000,
                '{"id":"item-question","threadId":"t","ordinal":5000,"type":"user_input_request","requestId":"req-ask-ready","status":"pending","questions":[]}');
            "#,
        )
        .unwrap();

    store
        .conn
        .execute_batch(
            "CREATE TEMP TABLE allowed(kind TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(kind, id));
             CREATE TEMP VIEW entities AS SELECT thread_id, kind, id, first_seq, seq, ordinal,
               CASE WHEN EXISTS(SELECT 1 FROM allowed WHERE allowed.kind = main.entities.kind AND allowed.id = main.entities.id)
                 THEN body ELSE json('unselected body') END AS body
             FROM main.entities;",
        )
        .unwrap();

    let allow = |pairs: &[(&str, &str)]| {
        store.conn.execute("DELETE FROM allowed", []).unwrap();
        for (kind, id) in pairs {
            store
                .conn
                .execute("INSERT INTO allowed VALUES (?1, ?2)", params![kind, id])
                .unwrap();
        }
    };

    let db = store.reader();

    // Newest-first limit=1 in messages view: only the single newest message item, its message
    // row, the single latest run and its provider turn may have their bodies read. Pending
    // requests and question item checks must read zero bodies.
    allow(&[
        ("turnItems", "item-04999"),
        ("messages", "item-04999"),
        ("runs", "run-099"),
        ("providerTurns", "pt-099"),
    ]);
    let page = db
        .thread_read(
            "t",
            &ThreadReadQuery {
                view: ThreadReadView::Messages,
                selection: ThreadReadSelection::NewestFirst {
                    after: None,
                    before: None,
                    limit: 1,
                },
                run_limit: 1,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(page.item_count, 5_001);
    assert_eq!(page.run_count, 100);
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0]["position"], 4_999);
    assert_eq!(page.rows[0]["sourceItemId"], "item-04999");
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0]["id"], "item-04999");
    assert!(page.has_earlier, "older matching messages exist");
    assert!(!page.has_more, "newest-first never sets has_more");
    assert_eq!(page.pending_request_count, 3);
    assert_eq!(
        page.pending_requests,
        vec![
            json!({"requestId": "req-ask-ready", "kind": "user_input"}),
            json!({"requestId": "req-approval", "kind": "approval"}),
        ]
    );
    assert_eq!(page.recent_runs.len(), 1);
    assert_eq!(page.recent_runs[0]["id"], "run-099");
    assert_eq!(page.provider_turns.len(), 1);
    assert_eq!(page.provider_turns[0]["model"], "model-099");

    // Oldest-first limit=2 in activity view with run_limit=2.
    allow(&[
        ("turnItems", "item-00000"),
        ("turnItems", "item-00001"),
        ("messages", "item-00000"),
        ("runs", "run-099"),
        ("runs", "run-098"),
        ("providerTurns", "pt-099"),
        ("providerTurns", "pt-098"),
    ]);
    let oldest = db
        .thread_read(
            "t",
            &ThreadReadQuery {
                view: ThreadReadView::Activity,
                selection: ThreadReadSelection::OldestFirst {
                    after: -1,
                    limit: 2,
                },
                run_limit: 2,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(oldest.rows.len(), 2);
    assert_eq!(oldest.rows[0]["position"], 0);
    assert_eq!(oldest.rows[1]["position"], 1);
    assert!(oldest.has_more, "more activity items follow");
    assert!(!oldest.has_earlier, "nothing precedes after=-1");
    assert_eq!(oldest.recent_runs.len(), 2);
    assert_eq!(oldest.recent_runs[0]["id"], "run-099");
    assert_eq!(oldest.recent_runs[1]["id"], "run-098");

    // itemId bypasses view (command_execution in messages view) and reads only that body plus
    // latest run when run_limit=0.
    allow(&[("turnItems", "item-02501"), ("runs", "run-099")]);
    let by_id = db
        .thread_read(
            "t",
            &ThreadReadQuery {
                view: ThreadReadView::Messages,
                selection: ThreadReadSelection::ItemId("item-02501".into()),
                run_limit: 0,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(by_id.rows.len(), 1);
    assert_eq!(by_id.rows[0]["position"], 2_501);
    assert_eq!(by_id.rows[0]["sourceItemId"], "item-02501");
    assert!(
        by_id.recent_runs.is_empty(),
        "run_limit=0 returns no recent runs"
    );
    assert_eq!(by_id.latest_run.as_ref().unwrap()["id"], "run-099");
}

#[test]
fn thread_read_matches_full_projection_across_forks_side_chats_rollbacks_and_active_runs() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    store
        .conn
        .execute_batch(
            r#"
            INSERT INTO threads (id, project_id, deleted, activity_at, thread) VALUES
              ('anc', 'p', 1, '2026-03-01T00:00:00.000Z', '{"id":"anc","createdAt":"2026-03-01T00:00:00.000Z"}'),
              ('fork', 'p', 0, '2026-04-01T00:00:00.000Z',
                '{"id":"fork","createdAt":"2026-03-10T00:00:00.000Z","forkedFrom":{"type":"run","threadId":"anc","runId":"r-anc-2"}}'),
              ('side', 'p', 0, '2026-04-01T00:00:00.000Z',
                '{"id":"side","createdAt":"2026-03-10T00:00:00.000Z","forkedFrom":{"type":"run","threadId":"anc","runId":"r-anc-2"},"lineage":{"sideChat":true}}');

            INSERT INTO entities VALUES
              ('anc', 'runs', 'r-anc-1', 1, 1, 1, '{"id":"r-anc-1","ordinal":1,"status":"rolled_back","completedAt":"2026-03-05T00:00:00.000Z"}'),
              ('anc', 'runs', 'r-anc-2', 2, 2, 2, '{"id":"r-anc-2","ordinal":2,"status":"rolled_back","completedAt":"2026-03-20T00:00:00.000Z"}'),
              ('anc', 'runs', 'r-anc-3', 3, 3, 3, '{"id":"r-anc-3","ordinal":3,"status":"completed"}'),
              ('anc', 'turnItems', 'anc-rolled-before', 4, 4, 1, '{"id":"anc-rolled-before","threadId":"anc","ordinal":1,"runId":"r-anc-1","type":"user_message","text":"hidden"}'),
              ('anc', 'turnItems', 'anc-kept', 5, 5, 2, '{"id":"anc-kept","threadId":"anc","ordinal":2,"runId":"r-anc-2","type":"user_message","messageId":"anc-msg","text":"from deleted ancestor"}'),
              ('anc', 'turnItems', 'anc-tool', 6, 6, 3, '{"id":"anc-tool","threadId":"anc","ordinal":3,"runId":"r-anc-2","type":"command_execution","input":"ls","output":"ok"}'),
              ('anc', 'turnItems', 'anc-after-cut', 7, 7, 4, '{"id":"anc-after-cut","threadId":"anc","ordinal":4,"runId":"r-anc-3","type":"user_message","text":"too late"}'),
              ('anc', 'messages', 'anc-msg', 8, 8, NULL, '{"id":"anc-msg","createdBy":"user","creationSource":"web","text":"from deleted ancestor"}'),

              ('fork', 'runs', 'r-f-1', 10, 10, 1, '{"id":"r-f-1","ordinal":1,"status":"rolled_back"}'),
              ('fork', 'runs', 'r-f-2', 11, 11, 2, '{"id":"r-f-2","ordinal":2,"status":"running","activeAttemptId":"att-2"}'),
              ('fork', 'runs', 'r-f-3', 12, 12, 3, '{"id":"r-f-3","ordinal":3,"status":"queued","activeAttemptId":null}'),
              ('fork', 'providerTurns', 'pt-a', 13, 13, NULL, '{"id":"pt-a","runAttemptId":"att-2","ordinal":2,"model":"first-tie"}'),
              ('fork', 'providerTurns', 'pt-b', 14, 14, NULL, '{"id":"pt-b","runAttemptId":"att-2","ordinal":2,"model":"second-tie"}'),
              ('fork', 'turnItems', 'f-rolled', 15, 15, 1, '{"id":"f-rolled","threadId":"fork","ordinal":1,"runId":"r-f-1","type":"user_message","text":"rolled"}'),
              ('fork', 'turnItems', 'f-plan', 16, 16, 2, '{"id":"f-plan","threadId":"fork","ordinal":2,"runId":"r-f-2","type":"proposed_plan","markdown":"do x"}'),
              ('fork', 'turnItems', 'f-queued', 17, 17, 3, '{"id":"f-queued","threadId":"fork","ordinal":3,"runId":"r-f-3","type":"user_message","inputIntent":"queued_turn","text":"queued"}'),
              ('fork', 'turnItems', 'f-reply', 18, 18, 4, '{"id":"f-reply","threadId":"fork","ordinal":4,"runId":"r-f-2","type":"assistant_message","messageId":"m-reply","text":"done"}'),
              ('fork', 'messages', 'm-reply', 19, 19, NULL, '{"id":"m-reply","createdBy":"agent","creationSource":"mcp","senderThreadId":"parent-1","text":"done"}'),

              ('side', 'runs', 'r-s-1', 20, 20, 1, '{"id":"r-s-1","ordinal":1,"status":"completed"}'),
              ('side', 'turnItems', 's-msg', 21, 21, 1, '{"id":"s-msg","threadId":"side","ordinal":1,"runId":"r-s-1","type":"user_message","text":"local only"}');
            "#,
        )
        .unwrap();

    let db = store.reader();

    // Deleted ancestor itself is not readable.
    assert!(
        db.thread_read(
            "anc",
            &ThreadReadQuery {
                view: ThreadReadView::Activity,
                selection: ThreadReadSelection::OldestFirst {
                    after: -1,
                    limit: 10,
                },
                run_limit: 10,
            },
        )
        .unwrap()
        .is_none(),
        "deleted thread returns None"
    );

    // Fork inherits from deleted ancestor, keeps proposed_plan in messages view, hides rolled-back
    // and queued user items, and distinguishes latest queued run from active running run.
    let full = db.thread_projection("fork").unwrap().unwrap();
    let full_visible = full["visibleTurnItems"].as_array().unwrap();
    let activity = db
        .thread_read(
            "fork",
            &ThreadReadQuery {
                view: ThreadReadView::Activity,
                selection: ThreadReadSelection::OldestFirst {
                    after: -1,
                    limit: 50,
                },
                run_limit: 1,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(activity.item_count, full_visible.len());
    assert_eq!(activity.rows, *full_visible);
    assert_eq!(activity.run_count, 3);
    assert_eq!(activity.latest_run.as_ref().unwrap()["id"], "r-f-3");
    assert_eq!(activity.active_run.as_ref().unwrap()["id"], "r-f-2");
    assert_eq!(activity.recent_runs.len(), 1);
    assert_eq!(activity.recent_runs[0]["id"], "r-f-3");

    // Messages view preserves global visible positions (0 = anc-kept, 3 = f-plan, 4 = f-reply).
    let messages = db
        .thread_read(
            "fork",
            &ThreadReadQuery {
                view: ThreadReadView::Messages,
                selection: ThreadReadSelection::OldestFirst {
                    after: -1,
                    limit: 50,
                },
                run_limit: 10,
            },
        )
        .unwrap()
        .unwrap();
    let positions: Vec<u64> = messages
        .rows
        .iter()
        .map(|row| row["position"].as_u64().unwrap())
        .collect();
    let ids: Vec<&str> = messages
        .rows
        .iter()
        .map(|row| row["sourceItemId"].as_str().unwrap())
        .collect();
    assert_eq!(positions, vec![0, 3, 4]);
    assert_eq!(ids, vec!["anc-kept", "f-plan", "f-reply"]);
    assert_eq!(messages.messages.len(), 1);
    assert_eq!(messages.messages[0]["id"], "m-reply");
    assert_eq!(messages.messages[0]["senderThreadId"], "parent-1");

    // itemId finds inherited tool row and synthetic fork marker even in messages view.
    for target in ["anc-tool", "turn-item:fork:fork"] {
        let got = db
            .thread_read(
                "fork",
                &ThreadReadQuery {
                    view: ThreadReadView::Messages,
                    selection: ThreadReadSelection::ItemId(target.into()),
                    run_limit: 1,
                },
            )
            .unwrap()
            .unwrap();
        let expected: Vec<Value> = full_visible
            .iter()
            .filter(|row| row["sourceItemId"] == target)
            .cloned()
            .collect();
        assert_eq!(
            got.rows, expected,
            "itemId {target} matches full projection"
        );
    }

    // Side chat does not inherit ancestor history.
    let side = db
        .thread_read(
            "side",
            &ThreadReadQuery {
                view: ThreadReadView::Activity,
                selection: ThreadReadSelection::OldestFirst {
                    after: -1,
                    limit: 10,
                },
                run_limit: 10,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(side.item_count, 1);
    assert_eq!(side.rows[0]["sourceItemId"], "s-msg");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "synthetic 5k-row read comparison, run explicitly on Linux"]
fn synthetic_compare_thread_read_vs_full_projection_5k() {
    fn rchar_bytes() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .unwrap()
            .parse()
            .unwrap()
    }
    let path = std::env::temp_dir().join(format!("thread-read-5k-{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let store = Store::open(&path).unwrap();
    seed_thread_with_runs(&store.conn, 5_000, 4_096);
    store
        .conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA shrink_memory;")
        .unwrap();
    let db = store.reader();

    let query = ThreadReadQuery {
        view: ThreadReadView::Messages,
        selection: ThreadReadSelection::NewestFirst {
            after: None,
            before: None,
            limit: 1,
        },
        run_limit: 10,
    };

    let full_start = std::time::Instant::now();
    let full_before = rchar_bytes();
    let full = db.thread_projection("t").unwrap().unwrap();
    let full_elapsed = full_start.elapsed();
    let full_bytes = rchar_bytes() - full_before;

    let bounded_start = std::time::Instant::now();
    let bounded_before = rchar_bytes();
    let bounded = db.thread_read("t", &query).unwrap().unwrap();
    let bounded_elapsed = bounded_start.elapsed();
    let bounded_bytes = rchar_bytes() - bounded_before;

    eprintln!(
        "5k thread_projection: {full_elapsed:?}, {full_bytes} bytes; bounded thread_read(limit=1): {bounded_elapsed:?}, {bounded_bytes} bytes"
    );
    assert_eq!(
        bounded.item_count,
        full["visibleTurnItems"].as_array().unwrap().len()
    );
    assert!(
        bounded_bytes < full_bytes / 4,
        "bounded read ({bounded_bytes} B) should read far fewer bytes than full projection ({full_bytes} B)"
    );

    drop(store);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn work_progress_survives_restart_and_ignores_roster_rebroadcasts() {
    let dir = std::env::temp_dir().join(format!("conn-progress-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("engine.sqlite");
    let mut store = Store::open(&path).unwrap();
    let clock = std::sync::Arc::new(crate::clock::ManualClock::at(0));
    store.set_clock(clock.clone());
    let read = |store: &Store| {
        store
            .reader()
            .thread_read(
                "t",
                &ThreadReadQuery {
                    view: ThreadReadView::Activity,
                    selection: ThreadReadSelection::OldestFirst {
                        after: -1,
                        limit: 1,
                    },
                    run_limit: 1,
                },
            )
            .unwrap()
            .unwrap()
    };
    let append = |store: &mut Store, event, row| {
        clock.advance(std::time::Duration::from_secs(1));
        let mut tx = store.tx().unwrap();
        tx.append(Draft::new("t", event, row)).unwrap();
        tx.commit(None).unwrap();
    };
    append(
        &mut store,
        "thread.created",
        json!({"id":"t","projectId":"p","title":"T"}),
    );
    assert!(read(&store).last_work_progress_at.is_none());
    let mut roster = json!({"id":"pt","appThreadId":"t","status":"active","pendingBackgroundTasks":[
        {"taskId":"a","kind":"command"},{"taskId":"b","kind":"command"}
    ]});
    append(&mut store, "provider-thread.updated", roster.clone());
    assert!(read(&store).last_work_progress_at.is_none());
    append(
        &mut store,
        "turn-item.updated",
        json!({
            "id":"cmd","type":"command_execution","status":"completed","output":"done"
        }),
    );
    let start = read(&store);
    assert_eq!(
        start.last_work_progress_at.as_deref(),
        Some("1970-01-01T00:00:03.000Z")
    );
    roster["pendingBackgroundTasks"][0]["awaited"] = json!(true);
    roster["pendingBackgroundTasks"]
        .as_array_mut()
        .unwrap()
        .reverse();
    for _ in 0..2 {
        append(&mut store, "provider-thread.updated", roster.clone());
        let again = read(&store);
        assert_ne!(again.updated_at, start.updated_at);
        assert_eq!(again.last_work_progress_at, start.last_work_progress_at);
    }
    drop(store);
    let mut store = Store::open(&path).unwrap();
    clock.advance(std::time::Duration::from_secs(1));
    store.set_clock(clock);
    let mut tx = store.tx().unwrap();
    assert_eq!(
        crate::restart::lost_background_work(&mut tx, "t", None)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        tx.entity("t", "providerThreads", "pt").unwrap().unwrap()["pendingBackgroundTasks"],
        json!([])
    );
    tx.commit(None).unwrap();
    assert_eq!(
        read(&store).last_work_progress_at,
        start.last_work_progress_at
    );
    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn work_progress_follows_only_completion_holding_links_and_stops_at_a_cycle() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let clock = std::sync::Arc::new(crate::clock::ManualClock::at(0));
    store.set_clock(clock.clone());
    let mut tx = store.tx().unwrap();
    for (child, parent) in [("a", "b"), ("b", "c"), ("c", "a")] {
        tx.append(Draft::new(
            child,
            "thread.created",
            json!({
                "id":child,"projectId":"p","title":child,
                "lineage":{"relationshipToParent":"subagent","parentThreadId":parent}
            }),
        ))
        .unwrap();
    }
    let task = |child, status| json!({"id":child,"childThreadId":child,"status":status});
    for (child, parent) in [("a", "b"), ("b", "c"), ("c", "a")] {
        tx.append(Draft::new(
            parent,
            "subagent.updated",
            task(child, "running"),
        ))
        .unwrap();
    }
    tx.commit(None).unwrap();
    let at = |store: &Store, id: &str| {
        store
            .conn
            .query_row(
                "SELECT observed_ms FROM thread_work_progress WHERE thread_id=?1",
                [id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    clock.advance(std::time::Duration::from_secs(1));
    let mut tx = store.tx().unwrap();
    let mut item =
        json!({"id":"cmd","type":"command_execution","status":"running","output":"first"});
    tx.append(Draft::new("a", "turn-item.updated", item.clone()))
        .unwrap();
    tx.commit(None).unwrap();
    assert_eq!(at(&store, "c"), 1000);
    clock.advance(std::time::Duration::from_secs(1));
    let mut tx = store.tx().unwrap();
    item["updatedAt"] = json!(tx.now());
    tx.append(Draft::new("a", "turn-item.updated", item.clone()))
        .unwrap();
    let mut observed = task("b", "running");
    observed["completionDelivery"] = json!({"state":"acknowledged"});
    tx.append(Draft::new("c", "subagent.updated", observed))
        .unwrap();
    tx.commit(None).unwrap();
    assert_eq!(at(&store, "c"), 1000);
    let mut tx = store.tx().unwrap();
    tx.append(Draft::new("c", "subagent.updated", task("b", "completed")))
        .unwrap();
    tx.commit(None).unwrap();
    clock.advance(std::time::Duration::from_secs(1));
    let mut tx = store.tx().unwrap();
    item["output"] = json!("next");
    tx.append(Draft::new("a", "turn-item.updated", item))
        .unwrap();
    tx.commit(None).unwrap();
    assert_eq!(at(&store, "b"), 3000);
    assert_eq!(at(&store, "c"), 2000, "a completed child cannot refresh c");
}

#[test]
fn old_commands_only_count_while_awaited_even_during_another_run() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut tx = store.tx().unwrap();
    tx.append(Draft::new(
        "t",
        "thread.created",
        json!({"id":"t","projectId":"p","title":"T"}),
    ))
    .unwrap();
    tx.append(Draft::new(
        "t",
        "run.updated",
        json!({"id":"new","status":"running","ordinal":2}),
    ))
    .unwrap();
    for run in ["old", "new"] {
        tx.append(Draft::new(
            "t",
            "turn-item.updated",
            json!({
                "id":format!("cmd-{run}"), "type":"command_execution","runId":run,"status":"running"
            }),
        ))
        .unwrap();
    }
    assert!(tx.command_is_work("t", "cmd-new").unwrap());
    assert!(!tx.command_is_work("t", "before-item").unwrap());
    assert!(!tx.command_is_work("t", "cmd-old").unwrap());
    tx.append(Draft::new(
        "t",
        "provider-thread.updated",
        json!({
            "id":"pt","appThreadId":"t","pendingBackgroundTasks":[
                {"taskId":"123","itemId":"cmd-old","kind":"command","awaited":true}
            ]
        }),
    ))
    .unwrap();
    assert!(tx.command_is_work("t", "cmd-old").unwrap());
    tx.append(Draft::new(
        "t",
        "run.updated",
        json!({"id":"new","status":"completed","ordinal":2}),
    ))
    .unwrap();
    assert!(!tx.command_is_work("t", "cmd-new").unwrap());
    assert!(tx.command_is_work("t", "cmd-old").unwrap());

    tx.append(Draft::new(
        "t",
        "turn-item.updated",
        json!({
            "id":"cmd-old","type":"command_execution","runId":"old","status":"completed"
        }),
    ))
    .unwrap();
    assert!(
        !tx.command_is_work("t", "cmd-old").unwrap(),
        "a stale wait cannot revive a command"
    );
}

#[test]
fn command_is_work_only_for_running_commands_on_active_runs_or_native_turns() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let mut tx = store.tx().unwrap();
    for (thread, run) in [("root", Some("run")), ("child", None)] {
        tx.append(Draft::new(
            thread,
            "thread.created",
            json!({"id":thread,"projectId":"p","title":thread}),
        ))
        .unwrap();
        if let Some(run) = run {
            tx.append(Draft::new(
                thread,
                "run.updated",
                json!({"id":run,"status":"running","ordinal":1}),
            ))
            .unwrap();
        }
        tx.append(Draft::new(
            thread,
            "provider-turn.updated",
            json!({"id":"turn","status":"running"}),
        ))
        .unwrap();
        for (kind, status, expected) in [
            ("command_execution", "completed", false),
            ("dynamic_tool", "running", false),
            ("command_execution", "running", true),
        ] {
            tx.append(Draft::new(
                thread,
                "turn-item.updated",
                json!({
                    "id":"item","runId":run,"providerTurnId":"turn","type":kind,"status":status
                }),
            ))
            .unwrap();
            assert_eq!(
                tx.command_is_work(thread, "item").unwrap(),
                expected,
                "{thread} {kind} {status}"
            );
        }
    }
    tx.append(Draft::new(
        "child",
        "provider-turn.updated",
        json!({"id":"turn","status":"completed"}),
    ))
    .unwrap();
    assert!(!tx.command_is_work("child", "item").unwrap());
}

#[test]
fn workflow_durations_alone_never_count_as_progress() {
    let mut store = Store::open(Path::new(":memory:")).unwrap();
    let clock = std::sync::Arc::new(crate::clock::ManualClock::at(0));
    store.set_clock(clock.clone());
    let mut tx = store.tx().unwrap();
    tx.append(Draft::new(
        "t",
        "thread.created",
        json!({"id":"t","projectId":"p","title":"T"}),
    ))
    .unwrap();
    tx.commit(None).unwrap();
    let mut update = |workflow: &Value| {
        clock.advance(std::time::Duration::from_secs(1));
        let mut tx = store.tx().unwrap();
        tx.append(Draft::new(
            "t",
            "subagent.updated",
            json!({
                "id":"wf","status":"running","workflow":workflow,"updatedAt":tx.now()
            }),
        ))
        .unwrap();
        tx.commit(None).unwrap();
        store
            .conn
            .query_row(
                "SELECT observed_ms FROM thread_work_progress WHERE thread_id='t'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    let mut workflow = json!({"agents":[{"state":"running","toolCalls":1}],"phases":[]});
    assert_eq!(update(&workflow), 1000);
    workflow["durationMs"] = json!(5000);
    assert_eq!(update(&workflow), 1000);
    workflow["agents"][0]["durationMs"] = json!(6000);
    assert_eq!(update(&workflow), 1000);
    workflow["durationMs"] = json!(8000);
    workflow["agents"][0]["durationMs"] = json!(7000);
    assert_eq!(update(&workflow), 1000);
    workflow["agents"][0]["toolCalls"] = json!(2);
    assert_eq!(update(&workflow), 5000);
}
