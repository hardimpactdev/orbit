//! End-to-end bounded thread snapshot tests for single-run 5k-item histories: frame size,
//! dedupe (`textOmitted`) invariant, `/history` single-delivery recovery, queued user messages,
//! streaming state, disconnect/replay and rollback reset.

use std::collections::{HashMap, HashSet};

use super::*;

#[derive(Clone, Copy)]
enum SnapshotMode {
    Completed,
    Streaming,
}

/// Build a contract-valid single-run thread with 5,000 visible items (1 user message + 4,999
/// assistant messages of ~500 bytes each), plus special and message-only canonical messages.
async fn seed_single_run_5k(db: &TempDb, mode: SnapshotMode) -> (SqliteEngine, Arc<FakeProvider>) {
    let (engine, _) = open(db);
    dispatch(&engine, create("t1", "create-t1")).await;
    let mut stream = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut stream).await;
    dispatch(&engine, message("t1", "send-0", "initial prompt")).await;
    until_run_ends(&mut stream).await;

    let base = projection(&engine, "t1").await;
    let msg_template = base["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .unwrap()
        .clone();
    let item_template = base["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "assistant_message")
        .unwrap()
        .clone();
    let mut run_row = base["runs"].as_array().unwrap()[0].clone();
    let run_id = run_row["id"].as_str().unwrap().to_owned();

    drop(stream);
    engine.shutdown().await;
    drop(engine);

    let mut conn = rusqlite::Connection::open(db.path()).unwrap();
    conn.busy_timeout(Duration::from_secs(10)).unwrap();
    // Acquire the write reservation up front (BEGIN IMMEDIATE) so SQLite honors busy_timeout
    // instead of failing immediately with SQLITE_BUSY when upgrading a deferred read snapshot.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let base_ordinal: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(ordinal), 0) FROM entities WHERE thread_id = 't1' AND kind = 'turnItems'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let base_first_seq: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(first_seq), 0) FROM entities WHERE thread_id = 't1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut insert = tx
        .prepare("INSERT INTO entities VALUES ('t1', ?1, ?2, ?3, 1, ?4, ?5)")
        .unwrap();
    let pad = "x".repeat(480);
    let extra = 4_998_usize;
    for n in 1..=extra {
        let ordinal = base_ordinal + i64::try_from(n).unwrap();
        let first_seq = base_first_seq + i64::try_from(n * 2).unwrap();
        let msg_id = format!("m-{n:05}");
        let item_id = format!("i-{n:05}");
        let text = format!("reply-{n:05}-{pad}");
        let is_streaming = matches!(mode, SnapshotMode::Streaming) && (n == 5 || n == extra);

        let mut msg = msg_template.clone();
        msg["id"] = json!(msg_id);
        msg["text"] = json!(text);
        msg["streaming"] = json!(is_streaming);
        insert
            .execute(rusqlite::params![
                "messages",
                msg_id,
                first_seq,
                None::<i64>,
                msg.to_string()
            ])
            .unwrap();

        let mut item = item_template.clone();
        item["id"] = json!(item_id);
        item["ordinal"] = json!(ordinal);
        item["messageId"] = json!(msg_id);
        item["text"] = json!(text);
        item["streaming"] = json!(is_streaming);
        item["status"] = json!(if is_streaming { "running" } else { "completed" });
        insert
            .execute(rusqlite::params![
                "turnItems",
                item_id,
                first_seq + 1,
                ordinal,
                item.to_string()
            ])
            .unwrap();
    }

    // Add delegated completion, workflow script, message-only state, and (when streaming) an
    // older streaming message outside the 75-item window.
    let tail_first_seq = base_first_seq + i64::try_from(extra * 2 + 10).unwrap();
    let mut delegated = msg_template.clone();
    delegated["id"] = json!("m-delegated");
    delegated["text"] = json!("delegated wake");
    delegated["streaming"] = json!(false);
    delegated["delegatedCompletion"] =
        json!({"parentRunId": run_id, "generation": 1, "taskIds": ["task-1"]});
    insert
        .execute(rusqlite::params![
            "messages",
            "m-delegated",
            tail_first_seq + 1,
            None::<i64>,
            delegated.to_string()
        ])
        .unwrap();

    let mut workflow = msg_template.clone();
    workflow["id"] = json!("m-workflow");
    workflow["text"] = json!("workflow script body");
    workflow["streaming"] = json!(false);
    workflow["workflowScript"] = json!(true);
    insert
        .execute(rusqlite::params![
            "messages",
            "m-workflow",
            tail_first_seq + 2,
            None::<i64>,
            workflow.to_string()
        ])
        .unwrap();

    let mut msg_only = msg_template.clone();
    msg_only["id"] = json!("m-only");
    msg_only["text"] = json!("message-only state");
    msg_only["streaming"] = json!(false);
    insert
        .execute(rusqlite::params![
            "messages",
            "m-only",
            tail_first_seq + 3,
            None::<i64>,
            msg_only.to_string()
        ])
        .unwrap();

    if matches!(mode, SnapshotMode::Streaming) {
        let mut old_stream = msg_template;
        old_stream["id"] = json!("m-stream-old");
        old_stream["text"] = json!("older active stream");
        old_stream["streaming"] = json!(true);
        insert
            .execute(rusqlite::params![
                "messages",
                "m-stream-old",
                tail_first_seq + 4,
                None::<i64>,
                old_stream.to_string()
            ])
            .unwrap();
    }

    drop(insert);
    tx.commit().unwrap();
    drop(conn);

    let (engine, provider) = open(db);
    if matches!(mode, SnapshotMode::Streaming) {
        // Flip the seeded run to `running` after open so restart recovery does not cancel it.
        run_row["status"] = json!("running");
        run_row["completedAt"] = Value::Null;
        engine
            .inner()
            .write(move |tx| {
                tx.append(crate::store::Draft::new("t1", "run.updated", run_row))?;
                Ok(())
            })
            .await
            .unwrap();
    }

    (engine, provider)
}

#[tokio::test(flavor = "current_thread")]
async fn single_run_5k_snapshot_stays_bounded_preserves_dedupe_and_recovers_all_history_once() {
    for (name, mode) in [
        ("bounded-5k-complete", SnapshotMode::Completed),
        ("bounded-5k-streaming", SnapshotMode::Streaming),
    ] {
        let db = TempDb::new(name);
        let (engine, _) = seed_single_run_5k(&db, mode).await;

        let mut stream = engine
            .subscribe_thread(
                from_json(json!({
                    "threadId": "t1",
                    "acceptBoundedSnapshot": true,
                    "acceptCompactTurnItems": true,
                    "acceptDedupedBodies": true,
                    "requestCompletionMarker": true,
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let snapshot = next(&mut stream).await;
        let synced = next(&mut stream).await;
        assert_eq!(snapshot["kind"], "snapshot");
        assert_eq!(synced["kind"], "synchronized");

        // Encoded frame size must stay tightly bounded (far below the 3.08 MB single-run leak).
        let frame_bytes = snapshot.to_string().len();
        assert!(
            frame_bytes < 256 * 1024,
            "{name}: bounded snapshot frame too large ({frame_bytes} bytes)"
        );
        assert_eq!(snapshot["turnItemsOmitLocalVisible"], true);
        assert_eq!(snapshot["hasMoreHistory"], true);
        assert!(
            snapshot["historyCursor"].as_str().is_some(),
            "{name}: missing historyCursor"
        );
        assert!(
            snapshot["snapshotSequence"].as_u64().is_some(),
            "{name}: missing snapshotSequence"
        );
        assert!(
            snapshot["latestLocalTurnOrdinal"].as_u64().is_some(),
            "{name}: missing latestLocalTurnOrdinal"
        );

        let proj = &snapshot["projection"];
        let visible = proj["visibleTurnItems"].as_array().unwrap();
        let messages = proj["messages"].as_array().unwrap();
        assert_eq!(visible.len(), 75);
        assert!(
            proj["turnItems"].as_array().unwrap().is_empty(),
            "{name}: compact turnItems omits local visible rows"
        );

        let msg_texts: HashMap<&str, &str> = messages
            .iter()
            .filter_map(|m| Some((m["id"].as_str()?, m["text"].as_str()?)))
            .collect();
        for required in [
            "message:send-0",
            "m-delegated",
            "m-workflow",
            "m-only",
            "m-04924",
            "m-04998",
        ] {
            assert!(
                msg_texts.contains_key(required),
                "{name}: missing required canonical message {required}"
            );
        }
        if matches!(mode, SnapshotMode::Streaming) {
            assert!(
                msg_texts.contains_key("m-00005") && msg_texts.contains_key("m-stream-old"),
                "{name}: missing older active streaming messages"
            );
        }
        assert!(
            !msg_texts.contains_key("m-00001") && !msg_texts.contains_key("m-04923"),
            "{name}: older finalized recoverable duplicates must be trimmed"
        );

        // Verify `textOmitted` is never set without a matching canonical message body, and
        // restore window texts the way clients do.
        let mut omitted_count = 0_usize;
        let mut recovered: Vec<(String, String)> = visible
            .iter()
            .map(|row| {
                let item = &row["item"];
                let id = row["sourceItemId"].as_str().unwrap().to_owned();
                let text = if item["textOmitted"] == true {
                    omitted_count += 1;
                    let msg_id = item["messageId"].as_str().unwrap();
                    let body = *msg_texts
                        .get(msg_id)
                        .expect("textOmitted must always have matching message body");
                    assert!(!body.is_empty(), "restored body must be non-empty");
                    body.to_owned()
                } else {
                    item["text"].as_str().unwrap().to_owned()
                };
                (id, text)
            })
            .collect();
        assert_eq!(
            omitted_count, 75,
            "{name}: every window assistant message should dedupe against canonical messages"
        );

        // Page back through `/history` and verify full turn items without canonical messages
        // recover every visible ID and text exactly once.
        let mut cursor = snapshot["historyCursor"].as_str().map(str::to_owned);
        let mut pages = 0_usize;
        while let Some(next_cursor) = cursor {
            let crate::ThreadHistory::Page(page) = engine
                .thread_history_page("t1".into(), next_cursor, None, crate::HistoryView::Timeline)
                .await
                .unwrap()
            else {
                panic!("{name}: /history page failed");
            };
            assert!(
                page.get("messages").is_none(),
                "{name}: /history must return full turn items without canonical messages"
            );
            let mut chunk: Vec<(String, String)> = page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    assert!(
                        row["item"].get("textOmitted").is_none(),
                        "{name}: /history item must never set textOmitted"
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
            assert!(pages < 200, "{name}: history paging must terminate");
        }

        // Exact recovery: 1 user prompt + 1 initial assistant echo + 4,998 seeded replies = 5,000.
        assert_eq!(recovered.len(), 5_000, "{name}: total visible items");
        let unique_ids: HashSet<&str> = recovered.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            unique_ids.len(),
            5_000,
            "{name}: every visible ID recovered exactly once"
        );
        assert_eq!(recovered[0].1, "initial prompt");
        assert_eq!(recovered[1].1, "echo: initial prompt");
        let pad = "x".repeat(480);
        for (offset, (id, text)) in recovered.iter().skip(2).enumerate() {
            let n = offset + 1;
            assert_eq!(id, &format!("i-{n:05}"));
            assert_eq!(text, &format!("reply-{n:05}-{pad}"));
        }

        drop(stream);
        engine.shutdown().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn active_single_run_5k_with_queued_follow_up_keeps_75_row_window_and_queued_message() {
    let db = TempDb::new("bounded-5k-active-queued");
    let (engine, _) = seed_single_run_5k(&db, SnapshotMode::Streaming).await;

    dispatch(
        &engine,
        json!({
            "type": "message.dispatch",
            "commandId": "send-queued",
            "threadId": "t1",
            "messageId": "message:send-queued",
            "text": "queued follow-up prompt",
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "user",
            "creationSource": "web",
        }),
    )
    .await;

    let mut stream = engine
        .subscribe_thread(
            from_json(json!({
                "threadId": "t1",
                "acceptBoundedSnapshot": true,
                "acceptCompactTurnItems": true,
                "acceptDedupedBodies": true,
                "requestCompletionMarker": true,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let snap = next(&mut stream).await;
    let synced = next(&mut stream).await;
    assert_eq!(snap["kind"], "snapshot");
    assert_eq!(synced["kind"], "synchronized");

    // The queued follow-up turn item is hidden while queued, so no visible user turn appears
    // in the tail: the window stays at 75 rows and under 256 KiB while preserving both the
    // active run's user message and the queued user message.
    let frame_bytes = snap.to_string().len();
    assert!(
        frame_bytes < 256 * 1024,
        "active single-run with queued follow-up stays under 256 KiB ({frame_bytes} bytes)"
    );
    let proj = &snap["projection"];
    let visible = proj["visibleTurnItems"].as_array().unwrap();
    assert_eq!(visible.len(), crate::history::PAGE_POLICY.max_items);

    let msg_texts: HashMap<&str, &str> = proj["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| Some((m["id"].as_str()?, m["text"].as_str()?)))
        .collect();
    for required in [
        "message:send-0",
        "message:send-queued",
        "m-delegated",
        "m-workflow",
        "m-only",
        "m-00005",
        "m-stream-old",
        "m-04924",
        "m-04998",
    ] {
        assert!(
            msg_texts.contains_key(required),
            "missing required message {required}"
        );
    }
    assert!(
        !msg_texts.contains_key("m-00001") && !msg_texts.contains_key("m-04923"),
        "older finalized recoverable duplicates stay trimmed"
    );

    let mut omitted_count = 0_usize;
    let mut recovered: Vec<(String, String)> = visible
        .iter()
        .map(|row| {
            let item = &row["item"];
            let id = row["sourceItemId"].as_str().unwrap().to_owned();
            let text = if item["textOmitted"] == true {
                omitted_count += 1;
                let msg_id = item["messageId"].as_str().unwrap();
                let body = *msg_texts
                    .get(msg_id)
                    .expect("textOmitted must have matching message body");
                assert!(!body.is_empty(), "restored body must be non-empty");
                body.to_owned()
            } else {
                item["text"].as_str().unwrap().to_owned()
            };
            (id, text)
        })
        .collect();
    assert_eq!(
        omitted_count, 75,
        "every window assistant message should dedupe against canonical messages"
    );
    let mut cursor = snap["historyCursor"].as_str().map(str::to_owned);
    let mut pages = 0_usize;
    while let Some(next_cursor) = cursor {
        let crate::ThreadHistory::Page(page) = engine
            .thread_history_page("t1".into(), next_cursor, None, crate::HistoryView::Timeline)
            .await
            .unwrap()
        else {
            panic!("/history page failed");
        };
        assert!(
            page.get("messages").is_none(),
            "/history must return full turn items without canonical messages"
        );
        let mut chunk: Vec<(String, String)> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                assert!(
                    row["item"].get("textOmitted").is_none(),
                    "/history item must never set textOmitted"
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
    assert_eq!(
        recovered.len(),
        5_000,
        "queued item stays hidden from /history"
    );
    assert_eq!(recovered[0].1, "initial prompt");
    assert_eq!(recovered[1].1, "echo: initial prompt");

    drop(stream);
    engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn single_run_5k_preserves_queued_user_messages_replay_single_delivery_and_rollback() {
    let db = TempDb::new("bounded-5k-queued-reconnect");
    let (engine, _) = seed_single_run_5k(&db, SnapshotMode::Completed).await;

    // Start a live hanging run (which appends a visible newer user prompt at the tail,
    // triggering the 500-row / 1 MiB user-turn policy window) and queue a follow-up user
    // message behind it so no startup events race with the snapshot sequence.
    let mut watch = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut watch).await;
    dispatch(&engine, message("t1", "send-hang", "hang")).await;
    loop {
        let item = next(&mut watch).await;
        if item["event"]["type"] == "provider-turn.updated"
            && item["event"]["payload"]["status"] == "running"
        {
            break;
        }
    }
    drop(watch);
    dispatch(
        &engine,
        json!({
            "type": "message.dispatch",
            "commandId": "send-queued",
            "threadId": "t1",
            "messageId": "message:send-queued",
            "text": "queued follow-up prompt",
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "user",
            "creationSource": "web",
        }),
    )
    .await;

    let mut live = engine
        .subscribe_thread(
            from_json(json!({
                "threadId": "t1",
                "acceptBoundedSnapshot": true,
                "acceptCompactTurnItems": true,
                "acceptDedupedBodies": true,
                "requestCompletionMarker": true,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let snap = next(&mut live).await;
    let synced = next(&mut live).await;
    assert_eq!(snap["kind"], "snapshot");
    assert_eq!(synced["kind"], "synchronized");
    let visible = snap["projection"]["visibleTurnItems"].as_array().unwrap();
    assert_eq!(
        visible.len(),
        crate::history::PAGE_POLICY.max_turn_items,
        "newer visible user prompt activates the 500-row user-turn window"
    );
    let snap_bytes = snap.to_string().len();
    assert!(
        snap_bytes <= crate::history::PAGE_POLICY.max_encoded_bytes,
        "user-turn policy window stays within PAGE_POLICY.max_encoded_bytes ({snap_bytes} bytes)"
    );
    let msg_texts: HashMap<&str, &str> = snap["projection"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| Some((m["id"].as_str()?, m["text"].as_str()?)))
        .collect();
    assert!(
        msg_texts.contains_key("message:send-hang"),
        "active live run userMessageId preserved"
    );
    assert!(
        msg_texts.contains_key("message:send-queued"),
        "queued user message preserved"
    );
    assert!(
        msg_texts.contains_key("m-delegated") && msg_texts.contains_key("m-workflow"),
        "special messages preserved"
    );
    assert!(
        msg_texts.contains_key("m-04500") && msg_texts.contains_key("m-04998"),
        "500-row window canonical messages preserved"
    );
    assert!(
        !msg_texts.contains_key("m-00001") && !msg_texts.contains_key("m-04499"),
        "older finalized duplicates outside the 500-row window remain trimmed"
    );

    // Every `textOmitted` row in the 500-row window matches a canonical message, and `/history`
    // recovers all 5,001 visible items (5,000 from run 1 + `send-hang`) without loss.
    let mut omitted_count = 0_usize;
    let mut recovered: Vec<(String, String)> = visible
        .iter()
        .map(|row| {
            let item = &row["item"];
            let id = row["sourceItemId"].as_str().unwrap().to_owned();
            let text = if item["textOmitted"] == true {
                omitted_count += 1;
                let msg_id = item["messageId"].as_str().unwrap();
                let body = *msg_texts
                    .get(msg_id)
                    .expect("textOmitted must always have matching message body");
                assert!(!body.is_empty(), "restored body must be non-empty");
                body.to_owned()
            } else {
                item["text"].as_str().unwrap().to_owned()
            };
            (id, text)
        })
        .collect();
    assert_eq!(
        omitted_count,
        crate::history::PAGE_POLICY.max_turn_items,
        "every 500-row window message item should dedupe against canonical messages"
    );
    let mut cursor = snap["historyCursor"].as_str().map(str::to_owned);
    let mut pages = 0_usize;
    while let Some(next_cursor) = cursor {
        let crate::ThreadHistory::Page(page) = engine
            .thread_history_page("t1".into(), next_cursor, None, crate::HistoryView::Timeline)
            .await
            .unwrap()
        else {
            panic!("/history page failed");
        };
        assert!(
            page.get("messages").is_none(),
            "/history must return full turn items without canonical messages"
        );
        let mut chunk: Vec<(String, String)> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                assert!(
                    row["item"].get("textOmitted").is_none(),
                    "/history item must never set textOmitted"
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
    assert_eq!(recovered.len(), 5_001, "all 5,001 visible items recovered");
    let unique_ids: HashSet<&str> = recovered.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(unique_ids.len(), 5_001);
    assert_eq!(recovered[0].1, "initial prompt");
    assert_eq!(recovered[1].1, "echo: initial prompt");
    assert_eq!(recovered[5_000].1, "hang");
    let seq0 = snap["snapshotSequence"].as_u64().unwrap();

    // Commit one live streaming message update on the active run and verify single delivery on
    // the live stream, on `afterSequence` reconnect replay, and on `changesAfterSequence` resume.
    let live_run_id = snap["projection"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["userMessageId"] == "message:send-hang")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let seq1 = engine
        .inner()
        .write({
            let live_run_id = live_run_id.clone();
            move |tx| {
                let mut msg = tx.entity("t1", "messages", "m-04998")?.unwrap();
                msg["id"] = json!("m-live-stream");
                msg["runId"] = json!(live_run_id);
                msg["text"] = json!("streaming delta 1");
                msg["streaming"] = json!(true);
                let seq = tx.append(crate::store::Draft::new("t1", "message.updated", msg))?;
                Ok(seq)
            }
        })
        .await
        .unwrap();
    assert!(seq1 > seq0, "live write advances sequence");

    let live_event = next(&mut live).await;
    assert_eq!(live_event["kind"], "event");
    assert_eq!(live_event["sequence"], seq1);
    assert_eq!(live_event["event"]["payload"]["id"], "m-live-stream");

    // Reconnect with `afterSequence` -> single replay delivery of `seq1`, then `synchronized`.
    let mut replay_stream = engine
        .subscribe_thread(
            from_json(json!({
                "threadId": "t1",
                "afterSequence": seq0,
                "acceptBoundedSnapshot": true,
                "acceptCompactTurnItems": true,
                "acceptDedupedBodies": true,
                "requestCompletionMarker": true,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let replayed = next(&mut replay_stream).await;
    let replay_sync = next(&mut replay_stream).await;
    assert_eq!(replayed["kind"], "event");
    assert_eq!(replayed["sequence"], seq1);
    assert_eq!(replayed["event"]["payload"]["id"], "m-live-stream");
    assert_eq!(replay_sync["kind"], "synchronized");
    drop(replay_stream);

    // Reconnect with `changesAfterSequence` -> delivers changed row at `seq1` once, then `synchronized`.
    let mut changes_stream = engine
        .subscribe_thread(
            from_json(json!({
                "threadId": "t1",
                "changesAfterSequence": seq0,
                "acceptBoundedSnapshot": true,
                "acceptCompactTurnItems": true,
                "acceptDedupedBodies": true,
                "requestCompletionMarker": true,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let changed = next(&mut changes_stream).await;
    let changes_sync = next(&mut changes_stream).await;
    assert_eq!(changed["kind"], "event");
    assert_eq!(changed["sequence"], seq1);
    assert_eq!(changed["event"]["payload"]["id"], "m-live-stream");
    assert_eq!(changes_sync["kind"], "synchronized");
    drop(changes_stream);

    // Rollback the live run -> `changesAfterSequence` resets to a fresh bounded snapshot where
    // the rolled-back run's items are hidden and the snapshot stays compact.
    engine
        .inner()
        .write({
            let live_run_id = live_run_id.clone();
            move |tx| {
                let mut run = tx.entity("t1", "runs", &live_run_id)?.unwrap();
                run["status"] = json!("rolled_back");
                run["completedAt"] = json!(tx.now());
                tx.append(crate::store::Draft::new("t1", "run.updated", run))?;
                Ok(())
            }
        })
        .await
        .unwrap();

    let mut after_rollback = engine
        .subscribe_thread(
            from_json(json!({
                "threadId": "t1",
                "changesAfterSequence": seq0,
                "acceptBoundedSnapshot": true,
                "acceptCompactTurnItems": true,
                "acceptDedupedBodies": true,
                "requestCompletionMarker": true,
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let reset = next(&mut after_rollback).await;
    let reset_sync = next(&mut after_rollback).await;
    assert_eq!(
        reset["kind"], "snapshot",
        "rollback forces a fresh bounded snapshot on changesAfterSequence"
    );
    assert_eq!(reset_sync["kind"], "synchronized");
    assert!(
        reset["snapshotSequence"].as_u64().unwrap() > seq1,
        "reset snapshot advances sequence"
    );
    assert!(
        reset.to_string().len() < 256 * 1024,
        "post-rollback bounded snapshot stays compact"
    );
    let visible_after = reset["projection"]["visibleTurnItems"].as_array().unwrap();
    assert_eq!(
        visible_after.len(),
        crate::history::PAGE_POLICY.max_items,
        "rolling back the newer user prompt drops the window back to 75 rows"
    );
    assert!(
        visible_after
            .iter()
            .all(|row| row["item"]["runId"] != live_run_id.as_str()),
        "rolled-back run items are hidden from visibleTurnItems"
    );
    let reset_msg_ids: HashSet<&str> = reset["projection"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        reset_msg_ids.contains("message:send-queued"),
        "queued user message remains preserved after rollback"
    );

    drop(after_rollback);
    drop(live);
    engine.shutdown().await;
}
