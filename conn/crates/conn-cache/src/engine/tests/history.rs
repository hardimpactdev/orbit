use super::*;

struct Transcript {
    id: String,
    snapshot: Value,
    event: Value,
}

impl Transcript {
    fn new() -> Self {
        let items = stream("thread_turn_stream.json");
        let snapshot = items[0].clone();
        let id = snapshot["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let event = items
            .into_iter()
            .find(|i| i["event"]["type"] == "turn-item.updated")
            .unwrap_or_else(|| panic!("assistant event"));
        Self {
            id,
            snapshot,
            event,
        }
    }

    fn item(&self, n: usize) -> Value {
        let mut row = self.event["event"]["payload"].clone();
        row["id"] = json!(format!("item-{n}"));
        row["ordinal"] = json!(n * 10);
        row["runId"] = json!(format!("run-{}", n / 7));
        row["messageId"] = json!(format!("message-{n}"));
        row["text"] = json!(format!("Reply {n}"));
        row
    }

    fn page(&self, range: std::ops::Range<usize>, newer: bool) -> OrchestrationV2ThreadHistoryPage {
        let cursor = (range.start > 0).then(|| format!("cursor-{}", range.start));
        let items: Vec<_> = range
            .map(|n| {
                json!({"position":n, "visibility":"local", "sourceThreadId":self.id,
            "sourceItemId":format!("item-{n}"), "item": self.item(n)})
            })
            .collect();
        from_json(
            json!({"snapshotSequence":9_000_000, "items":items, "hasMoreHistory": cursor.is_some(),
            "nextCursor":cursor, "hasNewer":newer}),
        )
        .unwrap_or_else(|e| panic!("history page: {e}"))
    }

    fn snapshot(&self, engine: &mut Engine, range: std::ops::Range<usize>) {
        let page = self.page(range, false);
        let mut snapshot = self.snapshot.clone();
        snapshot["snapshotSequence"] = json!(9_000_000);
        snapshot["projection"]["visibleTurnItems"] = json!(page.items);
        snapshot["historyCursor"] = json!(page.next_cursor);
        snapshot["hasMoreHistory"] = json!(page.has_more_history);
        engine.handle(
            &self.id,
            from_json(snapshot).unwrap_or_else(|e| panic!("snapshot: {e}")),
        );
    }

    fn send(&self, engine: &mut Engine, n: usize) {
        let mut event = self.event.clone();
        event["sequence"] = json!(9_000_001 + n);
        event["event"]["payload"] = self.item(n);
        engine.handle(
            &self.id,
            from_json(event).unwrap_or_else(|e| panic!("event: {e}")),
        );
    }

    fn check(&self, engine: &Engine) -> std::ops::Range<usize> {
        let state = engine
            .thread(&self.id)
            .unwrap_or_else(|| panic!("open thread"));
        let ids = state
            .entries
            .iter()
            .map(|e| {
                e.id()
                    .trim_start_matches("item-")
                    .parse::<usize>()
                    .unwrap_or_else(|_| panic!("bad id {}", e.id()))
            })
            .collect::<Vec<_>>();
        assert!(
            !ids.is_empty() && ids.len() <= 225,
            "bounded rows: {}",
            ids.len()
        );
        assert!(
            ids.windows(2).all(|pair| pair[0] + 1 == pair[1]),
            "gap or overlap: {ids:?}"
        );
        assert!(state.entry_timings.len() <= 225, "bounded metadata");
        assert_eq!(state.has_more_history, ids[0] != 0, "older edge");
        ids[0]..ids[0] + ids.len()
    }
}

async fn answer(pending: Option<Pending>) -> Option<Window> {
    pending
        .unwrap_or_else(|| panic!("request started"))
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

#[tokio::test]
async fn offline_reopen_seek_and_scroll_both_ways_without_gaps() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = dir.path().join("history.sqlite3");
    let t = Transcript::new();
    let id = &t.id;
    let mut first = engine(&path, Settings::default()).await;
    open(&mut first, id).await;
    t.snapshot(&mut first, 0..40);
    for n in 40..3000 {
        t.send(&mut first, n);
    }
    assert_eq!(t.check(&first).end, 3000);
    first.flush().await;
    drop(first);
    let mut e = engine(&path, Settings::default()).await;
    open(&mut e, id).await;
    assert_eq!(t.check(&e), 2925..3000, "one device page on cold open");
    for _ in 0..45 {
        let old = t.check(&e);
        if old.start == 0 {
            break;
        }
        let window = answer(e.older(id)).await;
        assert!(e.finish_older(id, window) > 0, "older page at {old:?}");
        assert!(t.check(&e).start < old.start);
    }
    assert_eq!(t.check(&e).start, 0);
    for _ in 0..45 {
        let old = t.check(&e);
        if old.end == 3000 {
            break;
        }
        let window = answer(e.newer(id)).await;
        assert!(e.finish_newer(id, window) > 0, "newer page at {old:?}");
        assert!(t.check(&e).end > old.end);
    }
    assert_eq!(t.check(&e).end, 3000);
    assert!(e.newer(id).is_none());
    let window = answer(e.seek(id, "item-1100")).await;
    assert!(e.finish_seek(id, window));
    let before = t.check(&e);
    assert!(before.contains(&1100) && before.len() <= 75);
    e.set_history_anchor(id, Some("item-1100"));
    for n in 3000..3300 {
        t.send(&mut e, n);
    }
    assert_eq!(t.check(&e), before, "live events cannot cross a gap");
    let window = answer(e.latest(id)).await;
    assert!(e.finish_seek(id, window));
    assert_eq!(t.check(&e), 3225..3300);
    e.set_history_anchor(id, Some("item-3233"));
    for n in 3300..3900 {
        t.send(&mut e, n);
    }
    assert!(t.check(&e).contains(&3233));
    assert!(e.thread(id).is_some_and(|s| s.has_newer_history));
    e.flush().await;
}

#[tokio::test]
async fn late_page_failure_retry_and_rollback_preserve_the_right_window() {
    let t = Transcript::new();
    let id = &t.id;
    let mut e = engine(Path::new(db::IN_MEMORY), Settings::default()).await;
    open(&mut e, id).await;
    t.snapshot(&mut e, 0..75);
    let late_failure = answer(e.seek(id, "offline-miss")).await;
    e.close_thread(id);
    open(&mut e, id).await;
    let old = answer(e.seek(id, "item-20")).await;
    assert!(!e.finish_seek(id, late_failure));
    assert!(e.thread(id).is_some_and(|s| s.loading_newer));
    e.close_thread(id);
    open(&mut e, id).await;
    let current = answer(e.seek(id, "item-65")).await;
    assert!(!e.finish_seek(id, old));
    assert!(e.thread(id).is_some_and(|s| s.loading_newer));
    assert!(e.finish_seek(id, current));
    let before = t.check(&e);
    let miss = answer(e.seek(id, "offline-miss")).await;
    assert!(!e.finish_seek(id, miss));
    assert_eq!(t.check(&e), before);
    let retry = answer(e.seek(id, "item-2")).await;
    assert!(e.finish_seek(id, retry));
    let newer = answer(e.newer(id)).await;
    e.reset(id);
    assert_eq!(e.finish_newer(id, newer), 0);
    assert!(e.newer(id).is_none());
    t.snapshot(&mut e, 0..8);
    assert_eq!(t.check(&e), 0..8);
    assert!(e.newer(id).is_none());
}

#[tokio::test]
async fn sparse_server_ranges_do_not_bridge_a_gap_or_move_the_resume_cursor() {
    let t = Transcript::new();
    let id = &t.id;
    let mut e = engine(Path::new(db::IN_MEMORY), Settings::default()).await;
    t.snapshot(&mut e, 400..425);
    e.flush().await;
    for (range, edge) in [
        (100..120, None),
        (80..100, Some(1000.)),
        (120..140, Some(1190.)),
        (370..400, Some(4000.)),
    ] {
        let mut page = t.page(range, true);
        page.snapshot_sequence += 10;
        e.write(id, page_write(id, &page, edge).unwrap_or_default());
        e.flush().await;
    }
    open(&mut e, id).await;
    assert_eq!(t.check(&e), 370..425);
    assert_eq!(e.cursor(id), Some(9_000_000));
    let seek = answer(e.seek(id, "item-110")).await;
    assert!(e.finish_seek(id, seek));
    assert_eq!(t.check(&e), 80..140);
    assert_eq!(
        e.thread(id).and_then(|s| s.history_cursor.as_deref()),
        Some("cursor-80")
    );
    let miss = answer(e.newer(id)).await;
    assert_eq!(
        e.finish_newer(id, miss),
        0,
        "the missing range needs a server request"
    );
    assert_eq!(t.check(&e), 80..140);
    t.snapshot(&mut e, 0..5);
    let miss = answer(e.seek(id, "item-110")).await;
    assert!(!e.finish_seek(id, miss), "snapshot invalidates sparse rows");
}

/// A device with only the tail, reading a distant prompt over HTTP, then
/// revisiting the same range without the server.
#[tokio::test]
async fn server_seek_retry_edges_and_legacy_fallback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let addr = listener.local_addr().unwrap_or_else(|e| panic!("{e}"));
    let mut t = Transcript::new();
    let mut run = t.snapshot["projection"]["runs"][0].clone();
    run["status"] = json!("completed");
    run["id"] = json!("run-55");
    let mut last = run.clone();
    last["ordinal"] = json!(58);
    last["id"] = json!("run-57");
    t.snapshot["projection"]["runs"] = json!([run, last]);
    let mut legacy = t.page(380..400, false);
    legacy.has_newer = None;
    let mut inherited = t.page(50..70, true);
    for row in &mut inherited.items {
        row.source_thread_id = "parent".into();
        row.visibility = conn_contract::OrchestrationV2ProjectedTurnItemVisibility::Inherited;
    }
    let responses = [
        (
            "aroundItemId=item-110",
            "503 Service Unavailable",
            Value::Null,
        ),
        (
            "aroundItemId=item-110",
            "200 OK",
            json!(t.page(100..120, true)),
        ),
        ("cursor=cursor-100", "200 OK", json!(t.page(80..100, true))),
        (
            "afterItemId=item-119",
            "200 OK",
            json!(t.page(120..140, true)),
        ),
        (
            "aroundItemId=item-375",
            "200 OK",
            json!(t.page(360..400, false)),
        ),
        ("aroundItemId=item-60", "200 OK", json!(inherited)),
        ("afterItemId=item-69", "200 OK", json!(legacy)),
        (
            "aroundItemId=removed",
            "400 Bad Request",
            json!({"error":"invalid_history_cursor"}),
        ),
    ];
    let server = tokio::spawn(async move {
        for (expected, status, body) in responses {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap_or_else(|e| panic!("{e}"));
                let mut buf = [0; 4096];
                let len = stream.read(&mut buf).await.unwrap_or_default();
                let request = String::from_utf8_lossy(&buf[..len]);
                if !request.contains("/history?") {
                    continue;
                }
                assert!(
                    request.contains(&format!("/history?{expected} ")),
                    "expected {expected}"
                );
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .unwrap_or_else(|e| panic!("{e}"));
                break;
            }
        }
    });
    let config = conn_client::ServerConfig {
        http_base_url: url::Url::parse(&format!("http://{addr}")).unwrap_or_else(|e| panic!("{e}")),
        credential: conn_client::Credential::Bearer("test".into()),
    };
    let connection = Connection::start(config, &tokio::runtime::Handle::current()).0;
    let mut e = Engine::open_in_memory("env", connection, Settings::default())
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let id = &t.id;
    t.snapshot(&mut e, 380..400);
    open(&mut e, id).await;
    for success in [false, true] {
        let reply = answer(e.seek(id, "item-110")).await;
        assert_eq!(e.finish_seek(id, reply), success);
        assert_eq!(t.check(&e), if success { 100..120 } else { 380..400 });
    }
    let reply = answer(e.older(id)).await;
    assert_eq!(e.finish_older(id, reply), 20);
    let reply = answer(e.newer(id)).await;
    assert_eq!(e.finish_newer(id, reply), 20);
    assert_eq!(t.check(&e), 80..140);
    assert!(e.thread(id).expect("held").run_status("run-55").is_none());
    // An HTTP page can overlap the cached tail before we reach its device edge.
    let reply = answer(e.seek(id, "item-375")).await;
    assert!(e.finish_seek(id, reply));
    assert!(e.thread(id).expect("held").run_status("run-55").is_some());
    let reply = answer(e.seek(id, "item-60")).await;
    assert!(e.finish_seek(id, reply));
    assert_eq!(t.check(&e), 50..70);
    let reply = answer(e.newer(id)).await;
    assert_eq!(e.finish_newer(id, reply), 40);
    assert_eq!(
        t.check(&e),
        360..400,
        "legacy server returned unrelated rows"
    );
    let reply = answer(e.seek(id, "removed")).await;
    assert!(e.finish_seek(id, reply));
    assert_eq!(t.check(&e), 360..400, "deleted anchor");
    server.await.unwrap_or_else(|e| panic!("{e}"));
    let reply = answer(e.seek(id, "item-110")).await;
    assert!(e.finish_seek(id, reply));
    assert_eq!(t.check(&e), 80..140, "offline return");
}

#[tokio::test]
async fn legacy_oversized_snapshot_can_page_back_on_device() {
    let t = Transcript::new();
    let id = &t.id;
    let mut e = engine(Path::new(db::IN_MEMORY), Settings::default()).await;
    open(&mut e, id).await;
    t.snapshot(&mut e, 0..800);
    let state = e.thread(id).unwrap_or_else(|| panic!("held"));
    assert_eq!(state.entries.len(), 500);
    assert_eq!(state.entry_timings.len(), 500);
    assert_eq!(state.older_item_id(), Some("item-300"));
    let older = answer(e.older(id)).await;
    assert_eq!(e.finish_older(id, older), 75);
    assert_eq!(
        e.thread(id).and_then(ThreadState::older_item_id),
        Some("item-225")
    );
}

#[tokio::test]
async fn reloaded_pages_restore_only_their_runs_checkpoints_and_delegated_results() {
    let mut t = Transcript::new();
    let id = &t.id;
    let mut e = engine(Path::new(db::IN_MEMORY), Settings::default()).await;
    open(&mut e, id).await;
    let projection = &mut t.snapshot["projection"];
    let mut run = projection["runs"][0].clone();
    run["status"] = json!("completed");
    run["completedAt"] = json!("2026-11-13T09:03:59.027Z");
    projection["runs"] = Value::Array(
        (0..58)
            .map(|n| {
                run["id"] = json!(format!("run-{n}"));
                run["ordinal"] = json!(n + 1);
                run["userMessageId"] = if n == 55 {
                    json!("wake")
                } else {
                    json!(format!("prompt-{n}"))
                };
                run.clone()
            })
            .collect(),
    );
    projection["checkpoints"] = json!([{
        "id":"cp", "threadId":id, "scopeId":"scope", "runId":"run-55", "nodeId":"node",
        "parentCheckpointId":null, "ordinalWithinScope":1, "appRunOrdinal":56,
        "ref":"refs/conn/cp", "status":"ready", "capturedAt":"2026-11-13T09:04:00.000Z",
        "files":[{"path":"README.md","kind":"modified","additions":1,"deletions":0}]
    }]);
    let message = &mut projection["messages"][0];
    message["id"] = json!("wake");
    message["createdBy"] = json!("agent");
    message["creationSource"] = json!("server");
    message["text"] = json!("Delegated task node:delegated-task:test [completed]:\nVerified");
    let mut snapshot = t.snapshot.clone();
    let mut rows = json!(t.page(0..400, false).items);
    let receipt = &mut rows[386]["item"];
    receipt["type"] = json!("notification");
    receipt["source"] = json!({"kind":"delegated_task","taskIds":["node:delegated-task:test"]});
    receipt["outcome"] = json!("completed");
    receipt["summary"] = json!("Delegated task finished");
    receipt.as_object_mut().expect("item").remove("messageId");
    snapshot["projection"]["visibleTurnItems"] = rows;
    e.handle(id, from_json(snapshot).expect("snapshot"));
    let check = |e: &Engine| {
        let s = e.thread(id).expect("held");
        assert_eq!(
            s.checkpoint_for_run("run-55")
                .expect("checkpoint")
                .app_run_ordinal,
            Some(56)
        );
        assert!(s.run_status("run-55").is_some());
        assert!(s.run_timings["run-55"].completed_at_ms.is_some());
        assert_eq!(
            s.delegated_results("item-386").expect("receipt")[0].body,
            "Verified"
        );
    };
    check(&e);
    for direct in [true, false] {
        let reply = answer(e.seek(id, "item-10")).await;
        assert!(e.finish_seek(id, reply));
        let s = e.thread(id).expect("held");
        assert!(s.checkpoint_for_run("run-55").is_none());
        assert!(s.run_timings.len() < 12);
        if direct {
            let reply = answer(e.latest(id)).await;
            assert!(e.finish_seek(id, reply));
        } else {
            while let Some(pending) = e.newer(id) {
                let reply = answer(Some(pending)).await;
                assert!(e.finish_newer(id, reply) > 0);
                assert!(e.thread(id).expect("held").run_timings.len() <= 35);
            }
        }
        check(&e);
    }
}

#[tokio::test]
async fn latest_and_final_newer_join_live_events_after_the_device_read() {
    let t = Transcript::new();
    let id = &t.id;
    for latest in [true, false] {
        let mut e = engine(Path::new(db::IN_MEMORY), Settings::default()).await;
        open(&mut e, id).await;
        t.snapshot(&mut e, 0..100);
        let reply = answer(e.seek(id, "item-10")).await;
        assert!(e.finish_seek(id, reply));
        let reply = answer(if latest { e.latest(id) } else { e.newer(id) }).await;
        t.send(&mut e, 100);
        assert!(t.check(&e).end < 100);
        if latest {
            assert!(e.finish_seek(id, reply));
        } else {
            assert!(e.finish_newer(id, reply) > 0);
        }
        assert!(!e.thread(id).expect("held").has_newer_history);
        assert_eq!(t.check(&e).end, 101);
        t.send(&mut e, 101);
        assert_eq!(t.check(&e).end, 102);
    }
}

#[tokio::test]
async fn frozen_resume_cursor_does_not_keep_the_reader_in_history() {
    let t = Transcript::new();
    let id = &t.id;
    let mut e = engine(Path::new(db::IN_MEMORY), Settings::default()).await;
    open(&mut e, id).await;
    t.snapshot(&mut e, 0..100);
    let reply = answer(e.seek(id, "item-10")).await;
    assert!(e.finish_seek(id, reply));
    e.mark_stale(id);
    t.send(&mut e, 100);
    let reply = answer(e.latest(id)).await;
    assert_eq!(e.cursor(id), Some(9_000_000));
    assert!(e.finish_seek(id, reply));
    assert_eq!(t.check(&e).end, 101);
    assert!(e.newer(id).is_none());
}

/// A generic decode error (`mark_stale`) freezes the committed cursor without wiping cached rows
/// or older history on `resubscribe` / `open_thread`, while a scoped `refresh_thread` explicitly
/// resets the stream to fetch an authoritative snapshot.
#[tokio::test]
async fn stale_stream_preserves_committed_cursor_and_older_history_while_refresh_resets() {
    let t = Transcript::new();
    let id = &t.id;
    let mut e = engine(
        Path::new(db::IN_MEMORY),
        Settings {
            threads_in_memory: Some(0),
            ..Settings::default()
        },
    )
    .await;
    open(&mut e, id).await;
    t.snapshot(&mut e, 0..120);
    settle(&e, id).await;
    assert_eq!(
        e.cursor(id),
        Some(9_000_000),
        "initial snapshot commits cursor"
    );
    assert_eq!(
        e.resume_cursor(id),
        Some(9_000_000),
        "initial resume cursor uses committed cursor"
    );

    // Generic decode error marks stale: later live events must not advance the committed cursor,
    // and resubscribe / reopen must keep resuming from the last known good cursor without wiping
    // older cached history.
    e.mark_stale(id);
    t.send(&mut e, 120);
    settle(&e, id).await;
    assert_eq!(
        e.cursor(id),
        Some(9_000_000),
        "stale stream keeps last known good committed cursor"
    );
    assert_eq!(
        e.resume_cursor(id),
        Some(9_000_000),
        "resubscribe/open after generic decode error keeps committed cursor instead of wiping cache"
    );
    assert!(
        e.resubscribe(id),
        "resubscribe succeeds for subscribed stale thread"
    );
    assert_eq!(
        e.resume_cursor(id),
        Some(9_000_000),
        "resubscribe does not enter resetting or clear cursor"
    );
    e.close_thread(id);
    open(&mut e, id).await;
    assert_eq!(
        e.resume_cursor(id),
        Some(9_000_000),
        "reopening a stale thread preserves committed cursor"
    );
    let reply = answer(e.seek(id, "item-10")).await;
    assert!(
        e.finish_seek(id, reply),
        "older cached history remains intact after generic decode error"
    );

    // Scoped question-only reconcile explicitly calls `refresh_thread`, which resets to request
    // an authoritative snapshot (`resume_cursor == None`) until the snapshot arrives.
    assert!(
        e.refresh_thread(id),
        "scoped refresh_thread succeeds for subscribed thread"
    );
    assert_eq!(
        e.resume_cursor(id),
        None,
        "scoped refresh_thread requests a fresh authoritative snapshot"
    );
    let page = t.page(60..121, false);
    let mut fresh = t.snapshot.clone();
    fresh["snapshotSequence"] = json!(9_000_050);
    fresh["projection"]["visibleTurnItems"] = json!(page.items);
    fresh["historyCursor"] = json!(page.next_cursor);
    fresh["hasMoreHistory"] = json!(page.has_more_history);
    let generation = e.sub_generation.get(id).copied();
    e.handle_for(
        id,
        generation,
        from_json(fresh).unwrap_or_else(|err| panic!("{err}")),
    );
    settle(&e, id).await;
    assert_eq!(
        e.cursor(id),
        Some(9_000_050),
        "fresh snapshot advances committed cursor after scoped refresh"
    );
    assert_eq!(
        e.resume_cursor(id),
        Some(9_000_050),
        "fresh snapshot clears resetting/stale state"
    );
}

#[tokio::test]
async fn newer_with_a_gap_keeps_live_rows_out_and_replays_edits_once() {
    let t = Transcript::new();
    let id = &t.id;
    let mut e = engine(Path::new(db::IN_MEMORY), Settings::default()).await;
    open(&mut e, id).await;
    t.snapshot(&mut e, 0..250);
    let reply = answer(e.seek(id, "item-10")).await;
    assert!(e.finish_seek(id, reply));
    let reply = answer(e.newer(id)).await;
    for n in [12, 72] {
        let delta = json!({"kind":"event", "sequence":9_000_001+n,
            "event":{"type":"assistant.delta","payload":{"itemId":format!("item-{n}"),"delta":"!"}}});
        e.handle(id, from_json(delta).expect("delta"));
    }
    t.send(&mut e, 250);
    assert!(e.finish_newer(id, reply) > 0);
    assert!(t.check(&e).end < 250);
    let state = e.thread(id).expect("held");
    assert!(state.has_newer_history);
    for n in [12, 72] {
        assert!(
            matches!(&state.entries[n], conn_state::TimelineEntry::Assistant { markdown, .. }
            if markdown == &format!("Reply {n}!")),
            "{:?}",
            state.entries[n]
        );
    }
    let reply = answer(e.latest(id)).await;
    for mut item in stream("thread_permission_stream.json") {
        if matches!(item["sequence"].as_i64(), Some(22 | 23)) {
            item["sequence"] = json!(9_001_000 + item["sequence"].as_i64().expect("sequence"));
            item["event"]["threadId"] = json!(id);
            item["event"]["payload"]["threadId"] = json!(id);
            e.handle(id, from_json(item).expect("approval"));
        }
    }
    assert!(e.finish_seek(id, reply));
    let state = e.thread(id).expect("held");
    assert!(!state.has_newer_history);
    assert_eq!(state.pending_approvals().len(), 1);
    assert!(state.entries.iter().any(|entry| entry.id() == "item-250"));
}

#[tokio::test]
async fn an_overflowing_replay_requests_one_snapshot_instead_of_joining_a_gap() {
    let t = Transcript::new();
    let id = &t.id;
    let mut e = engine(Path::new(db::IN_MEMORY), Settings::default()).await;
    open(&mut e, id).await;
    t.snapshot(&mut e, 0..100);
    let reply = answer(e.seek(id, "item-10")).await;
    assert!(e.finish_seek(id, reply));
    let before = t.check(&e);
    let reply = answer(e.latest(id)).await;
    for n in 100..400 {
        t.send(&mut e, n);
    }
    assert!(!e.finish_seek(id, reply));
    assert_eq!(t.check(&e), before);
    assert!(e.resetting.contains(id));
    assert!(e.latest(id).is_none());
    assert!(e.newer(id).is_none());
    t.snapshot(&mut e, 325..400);
    assert_eq!(t.check(&e), 325..400);
    assert!(!e.thread(id).expect("held").has_newer_history);
    t.send(&mut e, 400);
    assert_eq!(t.check(&e).end, 401);
}

/// Desktop's ready window: the device counts whole turns from its newest row down, stops at
/// the turns asked for, and takes an older page beneath its tail only while the tail still
/// ends where the page was asked for.
#[tokio::test]
async fn ready_turns_count_whole_turns_and_extend_only_the_tail_they_measured() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let t = Transcript::new();
    let id = &t.id;
    let mut e = engine(&dir.path().join("ready.sqlite3"), Settings::default()).await;
    assert_eq!(
        Settings::default().ready_turns,
        None,
        "shared default unchanged"
    );
    // Every seventh row is a prompt; a steer between them never starts a turn.
    let prompt = |row: &mut Value, n: usize| {
        let intent = match n % 7 {
            0 => "turn_start",
            3 => "steer",
            _ => return,
        };
        row["type"] = json!("user_message");
        row["inputIntent"] = json!(intent);
        row["createdBy"] = json!("user");
        row["creationSource"] = json!("web");
        row["attachments"] = json!([]);
    };
    let page = |range: std::ops::Range<usize>| {
        let mut page =
            serde_json::to_value(t.page(range.clone(), false)).unwrap_or_else(|e| panic!("{e}"));
        for (row, n) in page["items"]
            .as_array_mut()
            .unwrap_or_else(|| panic!("items"))
            .iter_mut()
            .zip(range)
        {
            prompt(&mut row["item"], n);
        }
        from_json::<OrchestrationV2ThreadHistoryPage>(page).unwrap_or_else(|e| panic!("{e}"))
    };
    let window = page(950..1000);
    let mut snapshot = t.snapshot.clone();
    snapshot["snapshotSequence"] = json!(9_000_000);
    snapshot["projection"]["visibleTurnItems"] = json!(window.items);
    snapshot["historyCursor"] = json!(window.next_cursor);
    snapshot["hasMoreHistory"] = json!(true);
    e.handle(id, from_json(snapshot).unwrap_or_else(|e| panic!("{e}")));
    e.flush().await;

    let prompts = |range: std::ops::Range<usize>| range.filter(|n| n % 7 == 0).count();
    let Some(depth) = db::depth(&e.pool, "env", id, 10)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
    else {
        panic!("a stored thread has a depth");
    };
    assert_eq!(depth.turns, prompts(950..1000), "steers are not turns");
    assert_eq!(depth.older.as_deref(), Some("cursor-950"));
    assert!(depth.floor.is_some());
    let more = page(900..950);
    let stale = page_write(id, &more, depth.floor).unwrap_or_else(|| panic!("write"));
    assert!(
        !db::extend(&e.pool, "env", id, "cursor-0", stale)
            .await
            .unwrap_or_else(|e| panic!("{e}")),
        "a page for another tail is dropped"
    );
    let write = page_write(id, &more, depth.floor).unwrap_or_else(|| panic!("write"));
    assert!(
        db::extend(&e.pool, "env", id, "cursor-950", write)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
    );
    let deeper = db::depth(&e.pool, "env", id, 10)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or_else(|| panic!("depth"));
    assert_eq!(deeper.turns, 10, "counting stops at the turns asked for");
    let all = db::depth(&e.pool, "env", id, usize::MAX)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or_else(|| panic!("depth"));
    assert_eq!(all.turns, prompts(900..1000), "the page joined the tail");
    assert_eq!(all.older.as_deref(), Some("cursor-900"));
    assert!(all.floor < depth.floor);
    assert_eq!(
        db::depth(&e.pool, "env", "unknown", 10)
            .await
            .unwrap_or_else(|e| panic!("{e}")),
        None
    );
}
