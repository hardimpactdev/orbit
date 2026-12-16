use std::collections::HashSet;

use super::*;
use crate::{HistoryView, history::decode_cursor};

#[derive(Clone, Copy)]
enum SingleRunMode {
    Completed,
    Streaming,
}

fn seed_single_run(conn: &Connection, count: usize, mode: SingleRunMode) {
    conn.execute_batch(
        "INSERT INTO threads (id, project_id, activity_at, thread)
         VALUES ('t', 'p', '2026-04-01T00:00:00.000Z', '{\"id\":\"t\",\"title\":\"Single Run\"}')",
    )
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let mut insert = tx
        .prepare("INSERT INTO entities VALUES ('t', ?1, ?2, ?3, ?3, ?4, ?5)")
        .unwrap();
    let run_status = match mode {
        SingleRunMode::Completed => "completed",
        SingleRunMode::Streaming => "running",
    };
    let run = json!({
        "id": "run-0",
        "ordinal": 1,
        "status": run_status,
        "userMessageId": "m-00000",
    });
    insert
        .execute(params!["runs", "run-0", 1, 1, run.to_string()])
        .unwrap();
    let pad = "a".repeat(480);
    for n in 0..count {
        let seq = i64::try_from(n * 2 + 10).unwrap();
        let ordinal = i64::try_from(n).unwrap();
        let msg_id = format!("m-{n:05}");
        let item_id = format!("i-{n:05}");
        let text = format!("payload-{n:05}-{pad}");
        let streaming = matches!(mode, SingleRunMode::Streaming) && (n == 5 || n + 1 == count);
        let is_user = n == 0;
        let msg = json!({
            "id": msg_id,
            "runId": "run-0",
            "role": if is_user { "user" } else { "assistant" },
            "createdBy": if is_user { "user" } else { "agent" },
            "creationSource": "web",
            "text": text,
            "streaming": streaming,
            "createdAt": "2026-04-01T00:00:00.000Z",
        });
        insert
            .execute(params![
                "messages",
                msg_id,
                seq,
                None::<i64>,
                msg.to_string()
            ])
            .unwrap();
        let mut item = json!({
            "id": item_id,
            "threadId": "t",
            "ordinal": ordinal,
            "runId": "run-0",
            "type": if is_user { "user_message" } else { "assistant_message" },
            "status": if streaming { "running" } else { "completed" },
            "messageId": msg_id,
            "text": text,
            "streaming": streaming,
            "updatedAt": "2026-04-01T00:00:00.000Z",
        });
        if is_user {
            item["inputIntent"] = json!("turn_start");
            item["createdBy"] = json!("user");
        }
        insert
            .execute(params![
                "turnItems",
                item_id,
                seq + 1,
                ordinal,
                item.to_string()
            ])
            .unwrap();
    }
    drop(insert);
    tx.commit().unwrap();
}

#[test]
fn single_run_5k_bounded_snapshot_trims_before_hydration_and_recovers_all_via_history() {
    for mode in [SingleRunMode::Completed, SingleRunMode::Streaming] {
        let count = 5_000;
        let store = Store::open(Path::new(":memory:")).unwrap();
        seed_single_run(&store.conn, count, mode);

        // Add delegated completion, workflow script, message-only row, and (when streaming) a
        // queued follow-up run behind active `run-0` plus an older streaming message outside
        // the 75-item window. In Completed mode `run-0` stays the latest run so trimming is
        // exercised directly on `run-0` under `history::message_scope`.
        store
            .conn
            .execute_batch(
                r#"
                INSERT INTO entities VALUES
                  ('t', 'messages', 'm-delegated', 20003, 20003, NULL,
                    '{"id":"m-delegated","runId":"run-0","role":"user","text":"child done","delegatedCompletion":{"taskIds":["t1"]},"streaming":false}'),
                  ('t', 'messages', 'm-workflow', 20004, 20004, NULL,
                    '{"id":"m-workflow","runId":"run-0","role":"user","text":"script","workflowScript":true,"streaming":false}'),
                  ('t', 'messages', 'm-only', 20005, 20005, NULL,
                    '{"id":"m-only","runId":"run-0","role":"assistant","text":"message only state","streaming":false}');
                "#,
            )
            .unwrap();
        if matches!(mode, SingleRunMode::Streaming) {
            store
                .conn
                .execute_batch(
                    r#"
                    INSERT INTO entities VALUES
                      ('t', 'runs', 'run-q', 20000, 20000, 2,
                        '{"id":"run-q","ordinal":2,"status":"queued","userMessageId":"m-queued"}'),
                      ('t', 'messages', 'm-queued', 20001, 20001, NULL,
                        '{"id":"m-queued","runId":"run-q","role":"user","text":"queued prompt","streaming":false}'),
                      ('t', 'turnItems', 'i-queued', 20002, 20002, 5000,
                        '{"id":"i-queued","threadId":"t","ordinal":5000,"runId":"run-q","type":"user_message","inputIntent":"queued_turn","createdBy":"user","status":"pending","messageId":"m-queued","text":"queued prompt"}'),
                      ('t', 'messages', 'm-stream-old', 20006, 20006, NULL,
                        '{"id":"m-stream-old","runId":"run-0","role":"assistant","text":"still streaming","streaming":true}');
                    "#,
                )
                .unwrap();
        }

        // Guard: fail if bounded_thread reads the body of ANY trimmed message (m-00001..m-04924)
        // or ANY unselected turnItem (i-00000..i-04924, or hidden i-queued).
        store
            .conn
            .execute_batch(
                "CREATE TEMP TABLE allowed(kind TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(kind, id));
                 CREATE TEMP VIEW entities AS SELECT thread_id, kind, id, first_seq, seq, ordinal,
                   CASE WHEN kind NOT IN ('turnItems', 'messages')
                        OR EXISTS(SELECT 1 FROM allowed WHERE allowed.kind = main.entities.kind AND allowed.id = main.entities.id)
                     THEN body ELSE json('unselected body') END AS body
                 FROM main.entities;",
            )
            .unwrap();
        {
            let mut allow = store
                .conn
                .prepare("INSERT INTO allowed VALUES (?1, ?2)")
                .unwrap();
            allow.execute(params!["messages", "m-00000"]).unwrap();
            allow.execute(params!["messages", "m-delegated"]).unwrap();
            allow.execute(params!["messages", "m-workflow"]).unwrap();
            allow.execute(params!["messages", "m-only"]).unwrap();
            if matches!(mode, SingleRunMode::Streaming) {
                allow.execute(params!["messages", "m-queued"]).unwrap();
                allow.execute(params!["messages", "m-00005"]).unwrap();
                allow.execute(params!["messages", "m-stream-old"]).unwrap();
            }
            for n in (count - 75)..count {
                allow
                    .execute(params!["turnItems", format!("i-{n:05}")])
                    .unwrap();
                allow
                    .execute(params!["messages", format!("m-{n:05}")])
                    .unwrap();
            }
        }

        let db = store.reader();
        let bounded = db.bounded_thread("t").unwrap().unwrap();
        let visible = bounded.projection["visibleTurnItems"].as_array().unwrap();
        let messages = bounded.projection["messages"].as_array().unwrap();
        assert_eq!(visible.len(), 75, "window capped at 75 items");
        assert!(bounded.has_more_history, "older items remain in /history");
        assert!(
            bounded.history_cursor.is_some(),
            "cursor emitted for older items"
        );
        let msg_ids: HashSet<&str> = messages.iter().filter_map(|m| m["id"].as_str()).collect();
        for required in [
            "m-00000",
            "m-delegated",
            "m-workflow",
            "m-only",
            "m-04999",
            "m-04925",
        ] {
            assert!(msg_ids.contains(required), "must retain {required}");
        }
        if matches!(mode, SingleRunMode::Streaming) {
            assert!(
                msg_ids.contains("m-queued"),
                "queued follow-up message retained"
            );
            assert!(
                msg_ids.contains("m-00005") && msg_ids.contains("m-stream-old"),
                "active streaming messages outside window retained"
            );
        }
        assert!(
            !msg_ids.contains("m-00001") && !msg_ids.contains("m-04924"),
            "older finalized duplicates trimmed"
        );
        let expected_msgs = if matches!(mode, SingleRunMode::Streaming) {
            75 + 7
        } else {
            75 + 4
        };
        assert_eq!(messages.len(), expected_msgs);
        assert!(
            bounded.projection.to_string().len() < 256 * 1024,
            "bounded projection stays compact (< 256 KiB), got {} bytes",
            bounded.projection.to_string().len()
        );

        // Remove the temp view and verify /history recovers ALL 5,000 visible items exactly once
        // without canonical messages or textOmitted.
        store
            .conn
            .execute_batch("DROP VIEW entities; DROP TABLE allowed;")
            .unwrap();
        let mut recovered: Vec<(String, String)> = visible
            .iter()
            .map(|row| {
                (
                    row["sourceItemId"].as_str().unwrap().to_owned(),
                    row["item"]["text"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        let mut cursor = bounded.history_cursor;
        let mut pages = 0_usize;
        while let Some(next_cursor) = cursor {
            let page = db
                .history_page(
                    "t",
                    1,
                    &decode_cursor(&next_cursor).unwrap(),
                    None,
                    HistoryView::Timeline,
                )
                .unwrap()
                .unwrap();
            assert!(
                page.get("messages").is_none(),
                "/history returns full turn items without canonical messages"
            );
            let mut chunk: Vec<(String, String)> = page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    assert!(
                        row["item"].get("textOmitted").is_none(),
                        "/history item must not set textOmitted"
                    );
                    (
                        row["sourceItemId"].as_str().unwrap().to_owned(),
                        row["item"]["text"].as_str().unwrap().to_owned(),
                    )
                })
                .collect();
            chunk.append(&mut recovered);
            recovered = chunk;
            cursor = page["nextCursor"].as_str().map(str::to_owned);
            pages += 1;
            assert!(pages < 200, "history paging must terminate");
        }
        assert_eq!(recovered.len(), count);
        let pad = "a".repeat(480);
        for (n, (id, text)) in recovered.into_iter().enumerate() {
            assert_eq!(id, format!("i-{n:05}"));
            assert_eq!(text, format!("payload-{n:05}-{pad}"));
        }
    }
}

#[test]
fn completed_run_with_held_queued_run_follows_message_scope_and_visibility() {
    let count = 5_000;
    let store = Store::open(Path::new(":memory:")).unwrap();
    seed_single_run(&store.conn, count, SingleRunMode::Completed);
    store
        .conn
        .execute_batch(
            r#"
            INSERT INTO entities VALUES
              ('t', 'runs', 'run-q', 20000, 20000, 2,
                '{"id":"run-q","ordinal":2,"status":"queued","queueHeld":true,"userMessageId":"m-queued"}'),
              ('t', 'messages', 'm-queued', 20001, 20001, NULL,
                '{"id":"m-queued","runId":"run-q","role":"user","text":"queued prompt","streaming":false}'),
              ('t', 'turnItems', 'i-queued', 20002, 20002, 5000,
                '{"id":"i-queued","threadId":"t","ordinal":5000,"runId":"run-q","type":"user_message","inputIntent":"queued_turn","createdBy":"user","status":"pending","messageId":"m-queued","text":"queued prompt"}'),
              ('t', 'messages', 'm-delegated', 20003, 20003, NULL,
                '{"id":"m-delegated","runId":"run-0","role":"user","text":"child done","delegatedCompletion":{"taskIds":["t1"]},"streaming":false}'),
              ('t', 'messages', 'm-workflow', 20004, 20004, NULL,
                '{"id":"m-workflow","runId":"run-0","role":"user","text":"script","workflowScript":true,"streaming":false}'),
              ('t', 'messages', 'm-only', 20005, 20005, NULL,
                '{"id":"m-only","runId":"run-0","role":"assistant","text":"message only state","streaming":false}');
            "#,
        )
        .unwrap();

    // `run-q` is the latest run (ordinal 2), so under `history::message_scope` only `run-q`
    // (live + latest), the 75 window items of completed `run-0`, and special messages hydrate;
    // out-of-window completed-run messages (including `m-00000` and `m-only`) and hidden
    // `i-queued` are never read.
    store
        .conn
        .execute_batch(
            "CREATE TEMP TABLE allowed(kind TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(kind, id));
             CREATE TEMP VIEW entities AS SELECT thread_id, kind, id, first_seq, seq, ordinal,
               CASE WHEN kind NOT IN ('turnItems', 'messages')
                    OR EXISTS(SELECT 1 FROM allowed WHERE allowed.kind = main.entities.kind AND allowed.id = main.entities.id)
                 THEN body ELSE json('unselected body') END AS body
             FROM main.entities;",
        )
        .unwrap();
    {
        let mut allow = store
            .conn
            .prepare("INSERT INTO allowed VALUES (?1, ?2)")
            .unwrap();
        allow.execute(params!["messages", "m-queued"]).unwrap();
        allow.execute(params!["messages", "m-delegated"]).unwrap();
        allow.execute(params!["messages", "m-workflow"]).unwrap();
        for n in (count - 75)..count {
            allow
                .execute(params!["turnItems", format!("i-{n:05}")])
                .unwrap();
            allow
                .execute(params!["messages", format!("m-{n:05}")])
                .unwrap();
        }
    }

    let db = store.reader();
    let bounded = db.bounded_thread("t").unwrap().unwrap();
    let visible = bounded.projection["visibleTurnItems"].as_array().unwrap();
    let messages = bounded.projection["messages"].as_array().unwrap();
    assert_eq!(visible.len(), 75, "hidden queued_turn keeps 75-row window");
    let msg_ids: HashSet<&str> = messages.iter().filter_map(|m| m["id"].as_str()).collect();
    for required in [
        "m-queued",
        "m-delegated",
        "m-workflow",
        "m-04925",
        "m-04999",
    ] {
        assert!(msg_ids.contains(required), "must retain {required}");
    }
    for excluded in ["m-00000", "m-00001", "m-04924", "m-only"] {
        assert!(
            !msg_ids.contains(excluded),
            "non-latest completed run out-of-window message {excluded} stays excluded"
        );
    }
    assert_eq!(messages.len(), 75 + 3);
    assert!(
        bounded.projection.to_string().len() < 256 * 1024,
        "bounded projection stays compact (< 256 KiB)"
    );

    // `/history` still recovers all 5,000 visible items including `i-00000` while hiding `i-queued`.
    store
        .conn
        .execute_batch("DROP VIEW entities; DROP TABLE allowed;")
        .unwrap();
    let mut recovered: Vec<String> = visible
        .iter()
        .map(|row| row["sourceItemId"].as_str().unwrap().to_owned())
        .collect();
    let mut cursor = bounded.history_cursor;
    let mut pages = 0_usize;
    while let Some(next_cursor) = cursor {
        let page = db
            .history_page(
                "t",
                1,
                &decode_cursor(&next_cursor).unwrap(),
                None,
                HistoryView::Timeline,
            )
            .unwrap()
            .unwrap();
        assert!(
            page.get("messages").is_none(),
            "/history returns full turn items without canonical messages"
        );
        let mut chunk: Vec<String> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                assert!(
                    row["item"].get("textOmitted").is_none(),
                    "/history item must not set textOmitted"
                );
                row["sourceItemId"].as_str().unwrap().to_owned()
            })
            .collect();
        chunk.append(&mut recovered);
        recovered = chunk;
        cursor = page["nextCursor"].as_str().map(str::to_owned);
        pages += 1;
        assert!(pages < 200, "history paging must terminate");
    }
    assert_eq!(recovered.len(), count);
    assert_eq!(recovered.first().map(String::as_str), Some("i-00000"));
    assert_eq!(recovered.last().map(String::as_str), Some("i-04999"));
}

#[test]
fn ordinary_single_run_snapshot_keeps_all_messages_when_it_fits() {
    let store = Store::open(Path::new(":memory:")).unwrap();
    seed_single_run(&store.conn, 30, SingleRunMode::Completed);
    let bounded = store.reader().bounded_thread("t").unwrap().unwrap();
    assert_eq!(bounded.projection["messages"].as_array().unwrap().len(), 30);
    assert!(!bounded.has_more_history, "30 items fit in one snapshot");
}

#[test]
fn existing_store_migrates_message_descriptors_and_turn_item_message_index() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    seed_single_run(&conn, 10, SingleRunMode::Streaming);

    // Simulate a pre-migration store that already created `history_rows` without `streaming`,
    // `bytes`, `history_turn_item_messages`, or the `history_message_descriptors_v1` meta marker.
    let item = include_str!("../../outline_row.sql");
    let control = include_str!("../control_row.sql");
    let legacy_select = format!(
        "SELECT thread_id,kind,id,ifnull(ordinal,-1),first_seq,
        CASE
          WHEN kind='turnItems' THEN {item}
          WHEN NOT json_valid(body) THEN json_object('id',id,'invalid',1)
          WHEN kind='messages' THEN json_object('runId',body ->> '$.runId','special',
            body ->> '$.delegatedCompletion' IS NOT NULL OR body ->> '$.workflowScript'=1)
          ELSE {control}
        END"
    );
    let kinds = "('turnItems','messages','runs','attempts','nodes','providerTurns','subagents',
                'checkpoints','checkpointScopes','plans','contextHandoffs','runtimeRequests')";
    conn.execute_batch(&format!(
        "CREATE TABLE history_rows (
            thread_id TEXT NOT NULL, kind TEXT NOT NULL, id TEXT NOT NULL,
            ordinal INTEGER NOT NULL, first_seq INTEGER NOT NULL, descriptor TEXT NOT NULL,
            PRIMARY KEY(thread_id,kind,id)
        ) WITHOUT ROWID;
        INSERT INTO history_rows {legacy_select} FROM entities WHERE kind IN {kinds};
        CREATE INDEX history_outline_rows ON history_rows(thread_id,ordinal,id) WHERE kind='turnItems';
        CREATE INDEX history_messages ON history_rows(thread_id,descriptor ->> '$.runId') WHERE kind='messages';
        CREATE INDEX history_special_messages ON history_rows(thread_id,id)
            WHERE kind='messages' AND descriptor ->> '$.special'=1;"
    ))
    .unwrap();

    // Run migration twice to prove idempotency.
    schema::history_index(&conn).unwrap();
    schema::history_index(&conn).unwrap();

    let (streaming_last, bytes_last): (i64, i64) = conn
        .query_row(
            "SELECT descriptor ->> '$.streaming', descriptor ->> '$.bytes'
             FROM history_rows WHERE thread_id='t' AND kind='messages' AND id='m-00009'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(streaming_last, 1);
    assert!(bytes_last > 480, "message byte size backfilled");

    let streaming_first: i64 = conn
        .query_row(
            "SELECT descriptor ->> '$.streaming'
             FROM history_rows WHERE thread_id='t' AND kind='messages' AND id='m-00000'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(streaming_first, 0);

    // Triggers update streaming/bytes on write and roll back cleanly on ROLLBACK.
    conn.execute_batch(
        "BEGIN;
         UPDATE entities SET body = json_set(body, '$.streaming', json('false'))
           WHERE thread_id='t' AND kind='messages' AND id='m-00009';",
    )
    .unwrap();
    let during_tx: i64 = conn
        .query_row(
            "SELECT descriptor ->> '$.streaming'
             FROM history_rows WHERE thread_id='t' AND kind='messages' AND id='m-00009'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(during_tx, 0);
    conn.execute_batch("ROLLBACK;").unwrap();
    let after_rollback: i64 = conn
        .query_row(
            "SELECT descriptor ->> '$.streaming'
             FROM history_rows WHERE thread_id='t' AND kind='messages' AND id='m-00009'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after_rollback, 1);

    let has_index: bool = conn
        .prepare(
            "SELECT 1 FROM sqlite_schema WHERE type='index' AND name='history_turn_item_messages'",
        )
        .and_then(|mut stmt| stmt.exists([]))
        .unwrap();
    assert!(has_index, "history_turn_item_messages index created");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "synthetic 5k single-run bounded snapshot comparison, run explicitly on Linux"]
fn synthetic_compare_single_run_5k_bounded_snapshot() {
    fn rchar_bytes() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .unwrap()
            .parse()
            .unwrap()
    }
    let path = std::env::temp_dir().join(format!(
        "bounded-single-run-5k-{}.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let store = Store::open(&path).unwrap();
    seed_single_run(&store.conn, 5_000, SingleRunMode::Completed);
    store
        .conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA shrink_memory;")
        .unwrap();
    let db = store.reader();

    let full_start = std::time::Instant::now();
    let full_before = rchar_bytes();
    let full = db.thread_projection("t").unwrap().unwrap();
    let full_elapsed = full_start.elapsed();
    let full_bytes = rchar_bytes() - full_before;
    let full_json_len = full.to_string().len();

    let bounded_start = std::time::Instant::now();
    let bounded_before = rchar_bytes();
    let bounded = db.bounded_thread("t").unwrap().unwrap();
    let bounded_elapsed = bounded_start.elapsed();
    let bounded_bytes = rchar_bytes() - bounded_before;
    let bounded_json_len = bounded.projection.to_string().len();

    eprintln!(
        "5k single-run full: {full_elapsed:?}, rchar={full_bytes} B, json={full_json_len} B; \
         bounded: {bounded_elapsed:?}, rchar={bounded_bytes} B, json={bounded_json_len} B"
    );
    assert!(
        bounded_json_len < 256 * 1024,
        "bounded projection ({bounded_json_len} B) must stay far below the 3.08 MB leak"
    );
    assert!(
        bounded_bytes < full_bytes / 2,
        "bounded rchar ({bounded_bytes} B) should be far below full ({full_bytes} B)"
    );

    drop(store);
    let _ = std::fs::remove_file(&path);
}
