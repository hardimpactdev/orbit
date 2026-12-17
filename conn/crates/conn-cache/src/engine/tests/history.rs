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
        assert!(!ids.is_empty(), "non-empty window");
        assert!(
            ids.windows(2).all(|pair| pair[0] + 1 == pair[1]),
            "gap or overlap: {ids:?}"
        );
        assert!(
            state.entry_timings.len() <= state.entries.len(),
            "metadata bounded by loaded rows"
        );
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
    assert_eq!(
        t.check(&e),
        0..3000,
        "scrolling upward retains all loaded pages"
    );
    assert!(
        e.newer(id).is_none(),
        "already-loaded newer pages stay in memory with zero refetch on scroll down"
    );
    let window = answer(e.seek(id, "item-1100")).await;
    assert!(e.finish_seek(id, window));
    let before = t.check(&e);
    assert!(before.contains(&1100) && before.len() <= 75);
    e.set_history_anchor(id, Some("item-1100"));
    for n in 3000..3300 {
        t.send(&mut e, n);
    }
    assert_eq!(t.check(&e), before, "live events cannot cross a gap");
    for _ in 0..45 {
        let old = t.check(&e);
        if old.end == 3300 {
            break;
        }
        let window = answer(e.newer(id)).await;
        assert!(e.finish_newer(id, window) > 0, "newer page at {old:?}");
        assert!(t.check(&e).end > old.end);
        assert_eq!(
            t.check(&e).start,
            before.start,
            "scrolling newer after a seek retains loaded older rows"
        );
    }
    assert_eq!(t.check(&e).end, 3300);
    assert!(e.newer(id).is_none());
    let window = answer(e.latest(id)).await;
    assert!(e.finish_seek(id, window));
    assert_eq!(t.check(&e), 3225..3300);
    e.set_history_anchor(id, Some("item-3233"));
    for n in 3300..3900 {
        t.send(&mut e, n);
    }
    assert!(t.check(&e).contains(&3233));
    assert_eq!(t.check(&e), 3225..3900, "live arrivals retain loaded rows");
    assert!(e.thread(id).is_some_and(|s| !s.has_newer_history));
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
                let held = e.thread(id).expect("held");
                assert!(held.run_timings.len() <= held.entries.len());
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

fn turn_item(event_template: &Value, n: usize) -> Value {
    let mut row = event_template["event"]["payload"].clone();
    row["id"] = json!(format!("item-{n}"));
    row["ordinal"] = json!(n * 10);
    row["runId"] = json!(format!("run-{}", n / 2));
    row["messageId"] = json!(format!("message-{n}"));
    row["text"] = json!(format!("Turn {} row {n}", n / 2));
    if n.is_multiple_of(2) {
        row["type"] = json!("user_message");
        row["inputIntent"] = json!("turn_start");
        row["createdBy"] = json!("user");
        row["creationSource"] = json!("web");
        row["attachments"] = json!([]);
    }
    row
}

fn turn_page(
    event_template: &Value,
    thread: &str,
    range: std::ops::Range<usize>,
) -> OrchestrationV2ThreadHistoryPage {
    let cursor = (range.start > 0).then(|| format!("cursor-{}", range.start));
    let items: Vec<Value> = range
        .map(|n| {
            json!({
                "position": n,
                "visibility": "local",
                "sourceThreadId": thread,
                "sourceItemId": format!("item-{n}"),
                "item": turn_item(event_template, n),
            })
        })
        .collect();
    from_json(json!({
        "snapshotSequence": 9_000_000,
        "items": items,
        "hasMoreHistory": cursor.is_some(),
        "nextCursor": cursor,
        "hasNewer": false,
    }))
    .unwrap_or_else(|e| panic!("turn history page: {e}"))
}

fn turn_snapshot(
    transcript: &Transcript,
    thread: &str,
    seq: i64,
    range: std::ops::Range<usize>,
) -> Item {
    let page = turn_page(&transcript.event, thread, range);
    let mut snapshot = transcript.snapshot.clone();
    snapshot["snapshotSequence"] = json!(seq);
    snapshot["projection"]["thread"]["id"] = json!(thread);
    snapshot["projection"]["runs"] = json!([]);
    snapshot["projection"]["subagents"] = json!([]);
    snapshot["projection"]["visibleTurnItems"] = json!(page.items);
    snapshot["historyCursor"] = json!(page.next_cursor);
    snapshot["hasMoreHistory"] = json!(page.has_more_history);
    from_json(snapshot).unwrap_or_else(|e| panic!("turn snapshot: {e}"))
}

fn synced_item() -> Item {
    from_json(json!({ "kind": "synchronized" })).unwrap_or_else(|e| panic!("synchronized: {e}"))
}

fn live_subagent_event(
    seq: i64,
    parent: &str,
    task_id: &str,
    remote: Option<(&str, &str)>,
    status: &str,
) -> Item {
    let remote_child = remote
        .map(|(env, tid)| json!({ "environmentId": env, "threadId": tid, "label": "remote" }))
        .unwrap_or(Value::Null);
    from_json(json!({
        "kind": "event",
        "sequence": seq,
        "event": {
            "type": "subagent.updated",
            "id": format!("ev-{seq}"),
            "threadId": parent,
            "occurredAt": "2026-12-16T12:00:00Z",
            "payload": {
                "id": task_id,
                "threadId": parent,
                "runId": "run-1",
                "parentNodeId": "node-1",
                "origin": "provider_native",
                "createdBy": "agent",
                "driver": "codex",
                "providerInstanceId": "codex",
                "childThreadId": Value::Null,
                "remoteChild": remote_child,
                "prompt": "work",
                "status": status,
                "updatedAt": "2026-12-16T12:00:00Z"
            }
        }
    }))
    .unwrap_or_else(|e| panic!("subagent event: {e}"))
}

fn ready_settings(cap: usize) -> Settings {
    Settings {
        threads_in_memory: Some(0),
        max_background_subscriptions: Some(cap),
        cover_active: true,
        ready_turns: Some(10),
    }
}

struct HoldOnce {
    target: String,
    entered: oneshot::Sender<(String, String)>,
    release: oneshot::Receiver<()>,
}

struct TurnHistoryServer {
    addr: std::net::SocketAddr,
    requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    hold: std::sync::Arc<std::sync::Mutex<Option<HoldOnce>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TurnHistoryServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TurnHistoryServer {
    async fn start(event_template: Value) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| panic!("bind history server: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("local addr: {e}"));
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hold: std::sync::Arc<std::sync::Mutex<Option<HoldOnce>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let requests_loop = std::sync::Arc::clone(&requests);
        let hold_loop = std::sync::Arc::clone(&hold);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let event_template = event_template.clone();
                let requests = std::sync::Arc::clone(&requests_loop);
                let hold = std::sync::Arc::clone(&hold_loop);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let len = stream.read(&mut buf).await.unwrap_or_default();
                    let request = String::from_utf8_lossy(&buf[..len]);
                    let first_line = request.lines().next().unwrap_or_default();
                    let path_and_query = first_line.split_whitespace().nth(1).unwrap_or_default();
                    let Some((thread, cursor)) = path_and_query
                        .strip_prefix("/api/orchestration/threads/")
                        .and_then(|rest| rest.split_once("/history?cursor="))
                    else {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    };
                    let thread = thread.to_owned();
                    let cursor = cursor.to_owned();
                    requests
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((thread.clone(), cursor.clone()));
                    let held = {
                        let mut slot = hold
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if slot.as_ref().is_some_and(|h| h.target == thread) {
                            slot.take()
                        } else {
                            None
                        }
                    };
                    if let Some(hold_once) = held {
                        let _ = hold_once.entered.send((thread.clone(), cursor.clone()));
                        let _ = hold_once.release.await;
                    }
                    let end = cursor
                        .strip_prefix("cursor-")
                        .and_then(|n| n.parse::<usize>().ok())
                        .unwrap_or(0);
                    let start = end.saturating_sub(4);
                    let page = turn_page(&event_template, &thread, start..end);
                    let body =
                        serde_json::to_string(&page).unwrap_or_else(|e| panic!("page json: {e}"));
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            addr,
            requests,
            hold,
            task,
        }
    }

    fn connection(&self) -> Connection {
        let config = conn_client::ServerConfig {
            http_base_url: url::Url::parse(&format!("http://{}", self.addr))
                .unwrap_or_else(|e| panic!("server url: {e}")),
            credential: conn_client::Credential::Bearer("test".into()),
        };
        Connection::start(config, &tokio::runtime::Handle::current()).0
    }

    fn requests_for(&self, thread: &str) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(t, _)| t == thread)
            .map(|(_, cursor)| cursor.clone())
            .collect()
    }

    fn hold_next_for(
        &self,
        thread: &str,
    ) -> (oneshot::Receiver<(String, String)>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self
            .hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(HoldOnce {
            target: thread.to_owned(),
            entered: entered_tx,
            release: release_rx,
        });
        (entered_rx, release_tx)
    }
}

async fn wait_for_depth(engine: &Engine, thread: &str, want: usize) -> db::Depth {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let active = engine
            .filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .contains_key(thread);
        let depth = db::depth(&engine.pool, "env", thread, want)
            .await
            .unwrap_or_else(|e| panic!("depth for {thread}: {e}"));
        match depth {
            Some(ready) if !active && ready.turns >= want => return ready,
            other => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {thread} to reach {want} turns (active={active}, depth={other:?})"
                );
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Confirmed cold-probe latency scenario: among 30 idle top-level parents, a cold sidebar probe
/// outside the ordinary top 20 receives a 3-turn snapshot with an older cursor and `Synchronized`
/// without triggering automatic history backfill, both after and before the first `update_kept`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_only_watched_parent_does_not_backfill_history() {
    let transcript = Transcript::new();
    let server = TurnHistoryServer::start(transcript.event.clone()).await;
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let mut e = Engine::open(
        &dir.path().join("watch-only.sqlite3"),
        "env",
        server.connection(),
        ready_settings(20),
    )
    .await
    .unwrap_or_else(|err| panic!("open engine: {err}"));

    let parents = threads_of("parent", "idle", 30, 20);
    let shell = shell_with_children(&parents, &[]);
    e.update_kept(&shell);
    assert!(
        !e.is_subscribed("parent-00"),
        "oldest idle parent starts outside ordinary top 20"
    );
    assert!(
        e.is_subscribed("parent-29"),
        "newest idle parent is in ordinary top 20"
    );

    assert!(
        e.set_watched_parents(HashSet::from(["parent-00".to_owned()])),
        "cold sidebar probe subscribes parent-00"
    );
    assert!(
        e.is_subscribed("parent-00"),
        "watch-only parent is subscribed"
    );
    assert!(
        !e.is_fill_eligible("parent-00"),
        "watch-only parent is not eligible for automatic backfill"
    );

    // Re-running update_kept while watched keeps parent-00 subscribed without placing it in
    // live_kept or displacing any of the ordinary top 20 idle parents.
    e.update_kept(&shell);
    assert!(
        e.is_subscribed("parent-00"),
        "watched parent stays subscribed across update_kept"
    );
    assert!(
        !e.is_fill_eligible("parent-00"),
        "update_kept keeps watch-only parent ineligible for backfill"
    );
    for n in 10..30 {
        let id = format!("parent-{n:02}");
        assert!(
            e.is_fill_eligible(&id),
            "ordinary top-20 idle parent {id} stays fill-eligible"
        );
    }

    let generation = e.sub_generation.get("parent-00").copied();
    e.handle_for(
        "parent-00",
        generation,
        turn_snapshot(&transcript, "parent-00", 100, 18..24),
    );
    e.handle_for("parent-00", generation, synced_item());
    assert!(
        e.is_synchronized("parent-00"),
        "status-only probe reaches synchronized"
    );
    assert!(
        e.thread("parent-00").is_none(),
        "status-only probe never opens full transcript into memory"
    );
    e.flush().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    e.flush().await;

    assert!(
        server.requests_for("parent-00").is_empty(),
        "watch-only probe must trigger zero history fetches: {:?}",
        server.requests_for("parent-00")
    );
    let depth = db::depth(&e.pool, "env", "parent-00", 10)
        .await
        .unwrap_or_else(|err| panic!("depth: {err}"))
        .unwrap_or_else(|| panic!("stored snapshot depth"));
    assert_eq!(depth.turns, 3, "device holds only the 3-turn snapshot");
    assert_eq!(
        depth.older.as_deref(),
        Some("cursor-18"),
        "older cursor stays untouched"
    );

    // Releasing the cold probe unsubscribes it while retaining cached rows and zero fetches.
    assert!(
        e.set_watched_parents(HashSet::new()),
        "releasing cold probe updates watch set"
    );
    assert!(
        !e.is_subscribed("parent-00"),
        "released watch-only parent unsubscribes"
    );
    assert!(
        e.stored("parent-00"),
        "unsettled top-level parent retains its cached rows on disk"
    );
    assert!(
        server.requests_for("parent-00").is_empty(),
        "probe release triggers zero history fetches"
    );

    // Before the first update_kept (live_kept == None), a cold watch must also do zero fetches.
    let mut pre_kept = Engine::open(
        &dir.path().join("pre-kept.sqlite3"),
        "env",
        server.connection(),
        ready_settings(20),
    )
    .await
    .unwrap_or_else(|err| panic!("open pre_kept engine: {err}"));
    assert!(
        pre_kept.set_watched_parents(HashSet::from(["cold-before-kept".to_owned()])),
        "cold watch subscribes before first update_kept"
    );
    let generation = pre_kept.sub_generation.get("cold-before-kept").copied();
    pre_kept.handle_for(
        "cold-before-kept",
        generation,
        turn_snapshot(&transcript, "cold-before-kept", 100, 18..24),
    );
    pre_kept.handle_for("cold-before-kept", generation, synced_item());
    pre_kept.flush().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    pre_kept.flush().await;
    assert!(
        server.requests_for("cold-before-kept").is_empty(),
        "pre-update_kept watch-only probe must trigger zero history fetches: {:?}",
        server.requests_for("cold-before-kept")
    );
}

/// An already-synchronized watch-only parent schedules its needed ten-turn backfill without
/// waiting for another `Synchronized` once it becomes eligible via open, shell promotion
/// (working, attention, or entering the top-20 idle set), or a live subagent update.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn synced_watched_parent_backfills_when_promoted_to_eligible() {
    let transcript = Transcript::new();
    let server = TurnHistoryServer::start(transcript.event.clone()).await;
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let mut e = Engine::open(
        &dir.path().join("promotion.sqlite3"),
        "env",
        server.connection(),
        ready_settings(20),
    )
    .await
    .unwrap_or_else(|err| panic!("open engine: {err}"));

    let mut parents = threads_of("parent", "idle", 30, 20);
    let shell = shell_with_children(&parents, &[]);
    e.update_kept(&shell);

    let watched: HashSet<String> = [
        "parent-00",
        "parent-01",
        "parent-02",
        "parent-03",
        "parent-04",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert!(
        e.set_watched_parents(watched),
        "watch five overflow parents"
    );
    for id in [
        "parent-00",
        "parent-01",
        "parent-02",
        "parent-03",
        "parent-04",
    ] {
        let generation = e.sub_generation.get(id).copied();
        e.handle_for(id, generation, turn_snapshot(&transcript, id, 100, 18..24));
        e.handle_for(id, generation, synced_item());
        assert!(e.is_synchronized(id), "{id} synced as watch-only");
    }
    e.flush().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    for id in [
        "parent-00",
        "parent-01",
        "parent-02",
        "parent-03",
        "parent-04",
    ] {
        assert!(
            server.requests_for(id).is_empty(),
            "{id} has zero fetches before promotion"
        );
    }

    // 1. Open promotion without a second Synchronized.
    open(&mut e, "parent-00").await;
    let depth = wait_for_depth(&e, "parent-00", 10).await;
    assert_eq!(
        depth.turns, 10,
        "opened watched parent backfills to 10 turns"
    );

    // 2. Shell promotion: working (parent-01), attention (parent-02), top-20 idle (parent-03).
    for (id, spec) in &mut parents {
        if id == "parent-01" {
            *spec = "running|2026-11-20T00:01:00.000Z".to_owned();
        } else if id == "parent-02" {
            *spec = "attention|2026-11-20T00:02:00.000Z".to_owned();
        } else if id == "parent-03" {
            *spec = "idle|2026-11-21T00:00:00.000Z".to_owned();
        }
    }
    e.update_kept(&shell_with_children(&parents, &[]));
    for id in ["parent-01", "parent-02", "parent-03"] {
        let depth = wait_for_depth(&e, id, 10).await;
        assert_eq!(
            depth.turns, 10,
            "promoted already-synced watched parent {id} backfills to 10 turns"
        );
    }

    // 3. Live subagent promotion without a second Synchronized (including remote delegate tracking).
    let generation = e.sub_generation.get("parent-04").copied();
    let (_, live_changed) = e.handle_for_subagents(
        "parent-04",
        generation,
        live_subagent_event(
            101,
            "parent-04",
            "task-remote",
            Some(("env-remote", "remote-child-4")),
            "running",
        ),
    );
    assert!(live_changed, "live subagent arrival signals change");
    assert!(
        e.has_live_subagents("parent-04"),
        "parent-04 tracks live subagent"
    );
    assert_eq!(
        e.live_remote_children().len(),
        1,
        "linked remote delegate remains discoverable synchronously"
    );
    let depth = wait_for_depth(&e, "parent-04", 10).await;
    assert_eq!(
        depth.turns, 10,
        "watched parent promoted by live subagent backfills to 10 turns"
    );
}

/// Revoking fill eligibility or resetting cancels stale passes queued behind the fill gate or
/// mid-fetch, revalidates after acquiring a permit and before each fetch/write, and never blocks
/// or loses work when the thread becomes re-eligible or receives a fresh snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fill_cancellation_revokes_stale_passes_without_blocking_reeligibility_or_reset() {
    let transcript = Transcript::new();
    let server = TurnHistoryServer::start(transcript.event.clone()).await;
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let mut e = Engine::open(
        &dir.path().join("cancellation.sqlite3"),
        "env",
        server.connection(),
        ready_settings(20),
    )
    .await
    .unwrap_or_else(|err| panic!("open engine: {err}"));

    let parents = threads_of("parent", "idle", 30, 20);
    let shell = shell_with_children(&parents, &[]);
    e.update_kept(&shell);
    assert!(
        e.set_watched_parents(HashSet::from([
            "parent-00".to_owned(),
            "parent-01".to_owned(),
        ])),
        "watch parent-00 and parent-01"
    );

    // 1. Revoked while queued behind fill_gate permits (both eligibility loss while watched and
    //    full unsubscribe): zero fetches after permits release.
    let permits = e
        .fill_gate
        .clone()
        .acquire_many_owned(u32::try_from(READY_FILLS_AT_ONCE).unwrap_or(u32::MAX))
        .await
        .unwrap_or_else(|err| panic!("acquire fill_gate permits: {err}"));
    open(&mut e, "parent-00").await;
    let gen0 = e.sub_generation.get("parent-00").copied();
    e.handle_for(
        "parent-00",
        gen0,
        turn_snapshot(&transcript, "parent-00", 100, 18..24),
    );
    e.handle_for("parent-00", gen0, synced_item());
    open(&mut e, "parent-03").await;
    let gen3 = e.sub_generation.get("parent-03").copied();
    e.handle_for(
        "parent-03",
        gen3,
        turn_snapshot(&transcript, "parent-03", 100, 18..24),
    );
    e.handle_for("parent-03", gen3, synced_item());
    assert!(
        e.filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .contains_key("parent-00"),
        "parent-00 fill pass is queued while gate permits are held"
    );
    assert!(
        e.filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .contains_key("parent-03"),
        "parent-03 fill pass is queued while gate permits are held"
    );
    e.close_thread("parent-00");
    e.close_thread("parent-03");
    assert!(
        e.is_subscribed("parent-00"),
        "parent-00 stays subscribed as watch-only"
    );
    assert!(
        !e.is_subscribed("parent-03"),
        "unwatched overflow parent-03 unsubscribes on close"
    );
    assert!(
        !e.filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .contains_key("parent-00"),
        "closing back to watch-only revokes queued fill immediately"
    );
    assert!(
        !e.filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .contains_key("parent-03"),
        "unsubscribing revokes queued fill immediately"
    );
    drop(permits);
    e.flush().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    e.flush().await;
    assert!(
        server.requests_for("parent-00").is_empty(),
        "revoked queued watch-only pass must make zero history fetches after permit release"
    );
    assert!(
        server.requests_for("parent-03").is_empty(),
        "revoked unsubscribed pass must make zero history fetches after permit release"
    );

    // 2. Revoked mid-fetch when demoted back to watch-only: no further page fetched, stale reply
    //    is not written, and re-opening immediately starts a fresh pass that reaches 10 turns.
    let (entered_1, release_1) = server.hold_next_for("parent-01");
    open(&mut e, "parent-01").await;
    let gen1 = e.sub_generation.get("parent-01").copied();
    e.handle_for(
        "parent-01",
        gen1,
        turn_snapshot(&transcript, "parent-01", 100, 18..24),
    );
    e.handle_for("parent-01", gen1, synced_item());
    let (req_thread, req_cursor) =
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_1)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for parent-01 page 1"))
            .unwrap_or_else(|err| panic!("entered_1 closed: {err}"));
    assert_eq!(req_thread, "parent-01", "held fetch belongs to parent-01");
    assert_eq!(
        req_cursor, "cursor-18",
        "first fill request uses snapshot cursor"
    );

    e.close_thread("parent-01");
    assert!(
        e.is_subscribed("parent-01") && e.is_synchronized("parent-01"),
        "parent-01 remains subscribed and synced as watch-only"
    );
    let _ = release_1.send(());
    e.flush().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    e.flush().await;
    assert_eq!(
        server.requests_for("parent-01").len(),
        1,
        "revoked pass must not fetch page 2"
    );
    let depth_after_revoke = db::depth(&e.pool, "env", "parent-01", 10)
        .await
        .unwrap_or_else(|err| panic!("depth after revoke: {err}"))
        .unwrap_or_else(|| panic!("stored depth"));
    assert_eq!(
        depth_after_revoke.turns, 3,
        "revoked response must not extend device rows"
    );

    open(&mut e, "parent-01").await;
    let depth_repromoted = wait_for_depth(&e, "parent-01", 10).await;
    assert_eq!(
        depth_repromoted.turns, 10,
        "re-opening immediately starts a fresh pass without being blocked"
    );

    // 3. Reset while Pass 1 is still paused mid-fetch: Pass 2 runs on the fresh snapshot without
    //    waiting on or being erased by Pass 1.
    let (entered_2, release_2) = server.hold_next_for("parent-02");
    open(&mut e, "parent-02").await;
    let gen2_a = e.sub_generation.get("parent-02").copied();
    e.handle_for(
        "parent-02",
        gen2_a,
        turn_snapshot(&transcript, "parent-02", 100, 18..24),
    );
    e.handle_for("parent-02", gen2_a, synced_item());
    let (req_thread, _) = tokio::time::timeout(std::time::Duration::from_secs(5), entered_2)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for parent-02 page 1"))
        .unwrap_or_else(|err| panic!("entered_2 closed: {err}"));
    assert_eq!(req_thread, "parent-02", "held fetch belongs to parent-02");

    e.reset("parent-02");
    let gen2_b = e.sub_generation.get("parent-02").copied();
    assert_ne!(gen2_a, gen2_b, "reset allocates a new generation");
    e.handle_for(
        "parent-02",
        gen2_b,
        turn_snapshot(&transcript, "parent-02", 200, 18..24),
    );
    e.handle_for("parent-02", gen2_b, synced_item());

    // Pass 2 completes to 10 turns even before Pass 1's paused server handler is released.
    let depth_reset = wait_for_depth(&e, "parent-02", 10).await;
    assert_eq!(
        depth_reset.turns, 10,
        "fresh pass after reset completes without being blocked by stale pass"
    );
    let _ = release_2.send(());
    e.flush().await;
    let depth_final = db::depth(&e.pool, "env", "parent-02", 10)
        .await
        .unwrap_or_else(|err| panic!("final depth: {err}"))
        .unwrap_or_else(|| panic!("final stored depth"));
    assert_eq!(
        depth_final.turns, 10,
        "releasing stale server handler preserves fresh 10-turn depth"
    );
}

/// Ordinary active threads (working, attention, finishing linger, and normal top-20 idle threads)
/// keep ten-turn automatic backfill even when also watched in the sidebar, while an overflow
/// watch-only parent does not backfill automatically yet still supports explicit navigation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_active_lingering_and_top_idle_threads_still_backfill_ten_turns() {
    let transcript = Transcript::new();
    let server = TurnHistoryServer::start(transcript.event.clone()).await;
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let mut e = Engine::open(
        &dir.path().join("ordinary-active.sqlite3"),
        "env",
        server.connection(),
        ready_settings(20),
    )
    .await
    .unwrap_or_else(|err| panic!("open engine: {err}"));

    let mut threads = threads_of("idle", "idle", 25, 25);
    threads.push((
        "work-parent".to_owned(),
        "running|2026-11-01T00:00:00.000Z".to_owned(),
    ));
    threads.push((
        "attn-parent".to_owned(),
        "attention|2026-11-01T00:01:00.000Z".to_owned(),
    ));
    threads.push((
        "linger-parent".to_owned(),
        "running|2026-11-01T00:02:00.000Z".to_owned(),
    ));
    e.update_kept(&shell_with_children(&threads, &[]));

    // Transition linger-parent to idle so it enters finishing linger before Synchronized arrives.
    for (id, spec) in &mut threads {
        if id == "linger-parent" {
            *spec = "idle|2026-11-01T00:02:00.000Z".to_owned();
        }
    }
    let shell_lingering = shell_with_children(&threads, &[]);
    e.update_kept(&shell_lingering);
    assert!(
        e.lingering.contains_key("linger-parent"),
        "stopped active parent enters finishing linger"
    );

    // Watch all five parents in the sidebar: four are ordinarily eligible, one is overflow-only.
    assert!(
        e.set_watched_parents(HashSet::from([
            "work-parent".to_owned(),
            "attn-parent".to_owned(),
            "linger-parent".to_owned(),
            "idle-24".to_owned(),
            "idle-00".to_owned(),
        ])),
        "watch active, lingering, top-20 idle, and overflow idle parents"
    );
    e.update_kept(&shell_lingering);

    for id in [
        "work-parent",
        "attn-parent",
        "linger-parent",
        "idle-24",
        "idle-00",
    ] {
        let generation = e.sub_generation.get(id).copied();
        e.handle_for(id, generation, turn_snapshot(&transcript, id, 100, 18..24));
        e.handle_for(id, generation, synced_item());
    }

    for id in ["work-parent", "attn-parent", "linger-parent", "idle-24"] {
        let depth = wait_for_depth(&e, id, 10).await;
        assert_eq!(
            depth.turns, 10,
            "ordinarily eligible thread {id} keeps 10-turn coverage even while watched"
        );
    }

    e.flush().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        server.requests_for("idle-00").is_empty(),
        "overflow watch-only idle-00 still does zero automatic history fetches"
    );

    // Explicit older navigation still works on an overflow parent once opened.
    open(&mut e, "idle-00").await;
    let older = answer(e.older("idle-00")).await;
    assert!(
        e.finish_older("idle-00", older) > 0,
        "explicit older history navigation remains intact"
    );
}

#[tokio::test]
async fn normal_thread_eviction_preserves_disconnected_history_for_offline_restore() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = dir.path().join("eviction-history.sqlite3");
    let t = Transcript::new();
    let id = &t.id;
    let mut first = engine(&path, Settings::default()).await;
    assert_eq!(
        first.settings.threads_in_memory,
        Some(3),
        "default retention keeps 3 closed threads in memory"
    );

    open(&mut first, id).await;
    t.snapshot(&mut first, 400..425);
    let older_page = t.page(100..120, true);
    first.write(id, page_write(id, &older_page, None).unwrap_or_default());
    first.flush().await;
    first.close_thread(id);

    // Exceed the 3-thread in-memory cache so `id` is evicted while remaining in the kept set.
    for n in 1..=4 {
        let other = format!("other-thread-{n}");
        open(&mut first, &other).await;
        first.handle(&other, turn_snapshot(&t, &other, 9_000_000, 0..2));
        first.close_thread(&other);
    }
    assert!(
        !first.held.contains_key(id),
        "first thread should be evicted from memory after 4 newer threads close"
    );
    first.flush().await;
    drop(first);

    // Reopen offline on a fresh engine: both the live tail and disconnected history range remain.
    let mut offline = engine(&path, Settings::default()).await;
    open(&mut offline, id).await;
    assert_eq!(t.check(&offline), 400..425, "live tail restores offline");
    let seek = answer(offline.seek(id, "item-110")).await;
    assert!(
        offline.finish_seek(id, seek),
        "disconnected history range must survive normal in-memory eviction"
    );
    assert_eq!(
        t.check(&offline),
        100..120,
        "disconnected history span restores offline without network access"
    );
}
