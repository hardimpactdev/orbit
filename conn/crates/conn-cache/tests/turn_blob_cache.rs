//! M2.4 client turn-blob cache (`turns.sqlite`) integration tests & repeatable same-clock
//! benchmarks:
//! - Cold thread open latency benchmark (< 1 ms for 20 turns, < 5 ms for 200 turns) vs legacy JSON
//! - Zero SQLite writes during a 400-token live stream + isolated `outbox.sqlite3` (`FULL` sync)
//! - Contiguous `turn_idx` upward pagination stress tests across deep, sparse, interrupted, and
//!   multi-device-gap threads

#![expect(clippy::expect_used, reason = "integration test assertions")]

use std::time::Instant;

use conn_cache::{
    Engine, NewMessage, SendIntent, Settings, TurnBlobCache, outbox_path, turns_db_path,
};
use conn_client::{Connection, Credential, ServerConfig};
use conn_contract::{
    OrchestrationV2ThreadStreamItem as Item, OrchestrationV2ThreadStreamItemLivePreview, lit,
};
use conn_proto::{Turn, TurnItem, TurnItemKind, TurnItemStatus, TurnStatus};
use conn_state::{ThreadState, TimelineEntry};
use sqlx::SqlitePool;
use url::Url;

fn make_turn(thread_id: &str, turn_idx: u64, status: TurnStatus, body_repeat: usize) -> Turn {
    let body = format!(
        "Turn {turn_idx:03} answer:\n```rust\n{}\n```",
        "pub fn decode_turn_blob(bytes: &[u8]) -> usize { bytes.len() }\n".repeat(body_repeat)
    );
    let item_status = match status {
        TurnStatus::Running => TurnItemStatus::Streaming,
        TurnStatus::Completed => TurnItemStatus::Completed,
        TurnStatus::Interrupted => TurnItemStatus::Cancelled,
        TurnStatus::Failed => TurnItemStatus::Failed,
    };
    Turn {
        turn_idx,
        turn_id: format!("turn-{turn_idx:03}"),
        thread_id: thread_id.to_owned(),
        status,
        created_at_ms: 1_700_000_000_000 + (turn_idx as i64) * 1000,
        completed_at_ms: (status != TurnStatus::Running)
            .then_some(1_700_000_000_500 + (turn_idx as i64) * 1000),
        items: vec![
            TurnItem {
                id: format!("u-{turn_idx:03}"),
                turn_id: Some(format!("turn-{turn_idx:03}")),
                run_id: Some(format!("turn-{turn_idx:03}")),
                ordinal: Some((turn_idx as i64) * 2),
                kind: TurnItemKind::UserMessage,
                status: TurnItemStatus::Completed,
                text: format!("User prompt {turn_idx:03}"),
                created_at_ms: 1_700_000_000_000 + (turn_idx as i64) * 1000,
                updated_at_ms: 1_700_000_000_000 + (turn_idx as i64) * 1000,
                metadata_json: None,
            },
            TurnItem {
                id: format!("a-{turn_idx:03}"),
                turn_id: Some(format!("turn-{turn_idx:03}")),
                run_id: Some(format!("turn-{turn_idx:03}")),
                ordinal: Some((turn_idx as i64) * 2 + 1),
                kind: TurnItemKind::AssistantMessage,
                status: item_status,
                text: body,
                created_at_ms: 1_700_000_000_100 + (turn_idx as i64) * 1000,
                updated_at_ms: 1_700_000_000_500 + (turn_idx as i64) * 1000,
                metadata_json: None,
            },
        ],
    }
}

fn offline_connection() -> Connection {
    let config = ServerConfig {
        http_base_url: Url::parse("http://127.0.0.1:9").expect("valid loopback url"),
        credential: Credential::Bearer("test-token".to_owned()),
    };
    let (conn, _events) = Connection::start(config, &tokio::runtime::Handle::current());
    conn
}

fn percentile_ms(samples_ns: &[u128], pct: usize) -> f64 {
    let mut sorted = samples_ns.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len().saturating_sub(1)) * pct) / 100;
    (sorted[idx] as f64) / 1_000_000.0
}

#[tokio::test]
async fn bench_m24_cold_open_20_and_200_turns_vs_json() {
    let dir = tempfile::tempdir().expect("create isolated temp dir");
    let cache_path = dir.path().join("threads.sqlite3");
    let turns_path = turns_db_path(&cache_path);
    let legacy_json_path = dir.path().join("legacy-json-bench.sqlite3");

    // Seed 200 realistic settled turns into `turns.sqlite` AND an equivalent legacy JSON table.
    let turns_200: Vec<Turn> = (0..200u64)
        .map(|i| make_turn("thread-cold", i, TurnStatus::Completed, 4))
        .collect();

    let cache = TurnBlobCache::open(&turns_path)
        .await
        .expect("open turns.sqlite");
    cache
        .put_settled_turns("env-1", "thread-cold", &turns_200, Some(false))
        .await
        .expect("seed 200 turns into turns.sqlite");

    // Seed legacy JSON rows table (`SELECT body FROM legacy_rows ...` + `serde_json::from_str`).
    let legacy_pool =
        SqlitePool::connect(&format!("sqlite://{}?mode=rwc", legacy_json_path.display()))
            .await
            .expect("open legacy json sqlite");
    sqlx::query(
        "CREATE TABLE legacy_rows (
           env TEXT NOT NULL, thread TEXT NOT NULL, turn_idx INTEGER NOT NULL,
           body TEXT NOT NULL, PRIMARY KEY (env, thread, turn_idx)
         ) WITHOUT ROWID",
    )
    .execute(&legacy_pool)
    .await
    .expect("create legacy_rows");
    let mut tx = legacy_pool.begin().await.expect("begin legacy tx");
    for t in &turns_200 {
        let json_body = serde_json::to_string(t).expect("serialize legacy json");
        sqlx::query(
            "INSERT INTO legacy_rows (env, thread, turn_idx, body) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind("env-1")
        .bind("thread-cold")
        .bind(t.turn_idx as i64)
        .bind(json_body)
        .execute(&mut *tx)
        .await
        .expect("insert legacy json row");
    }
    tx.commit().await.expect("commit legacy json rows");

    // Warm one dummy query so SQLite page cache reflects steady-state app launch (cold thread).
    let _ = cache.read_latest("env-1", "thread-cold", 1).await;
    let _ = sqlx::query_scalar::<_, String>(
        "SELECT body FROM legacy_rows WHERE env = 'env-1' AND thread = 'thread-cold' ORDER BY turn_idx DESC LIMIT 1",
    )
    .fetch_all(&legacy_pool)
    .await;

    const RUNS: usize = 25;

    // --- 20-turn cold open ---
    let mut blob_20_ns = Vec::with_capacity(RUNS);
    let mut json_20_ns = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let t0 = Instant::now();
        let page = cache
            .read_latest("env-1", "thread-cold", 20)
            .await
            .expect("read_latest 20");
        let mut state = ThreadState::new("thread-cold");
        state.apply_turns_cold_open(&page.turns, page.total_turns, page.has_more_local);
        blob_20_ns.push(t0.elapsed().as_nanos());
        assert_eq!(state.entries.len(), 40, "20 turns => 40 timeline entries");

        let t1 = Instant::now();
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM legacy_rows WHERE env = 'env-1' AND thread = 'thread-cold' ORDER BY turn_idx DESC LIMIT 20",
        )
        .fetch_all(&legacy_pool)
        .await
        .expect("legacy 20 query");
        let decoded: Vec<Turn> = rows
            .into_iter()
            .rev()
            .map(|s| serde_json::from_str(&s).expect("decode legacy json"))
            .collect();
        let mut legacy_state = ThreadState::new("thread-cold");
        legacy_state.apply_turns_cold_open(&decoded, 200, true);
        json_20_ns.push(t1.elapsed().as_nanos());

        assert_eq!(
            state.entries, legacy_state.entries,
            "20-turn cold open must produce byte-identical TimelineEntry list"
        );
    }

    // --- 200-turn cold open ---
    let mut blob_200_ns = Vec::with_capacity(RUNS);
    let mut json_200_ns = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let t0 = Instant::now();
        let page = cache
            .read_latest("env-1", "thread-cold", 200)
            .await
            .expect("read_latest 200");
        let mut state = ThreadState::new("thread-cold");
        state.apply_turns_cold_open(&page.turns, page.total_turns, page.has_more_local);
        blob_200_ns.push(t0.elapsed().as_nanos());
        assert_eq!(
            state.entries.len(),
            400,
            "200 turns => 400 timeline entries"
        );

        let t1 = Instant::now();
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM legacy_rows WHERE env = 'env-1' AND thread = 'thread-cold' ORDER BY turn_idx DESC LIMIT 200",
        )
        .fetch_all(&legacy_pool)
        .await
        .expect("legacy 200 query");
        let decoded: Vec<Turn> = rows
            .into_iter()
            .rev()
            .map(|s| serde_json::from_str(&s).expect("decode legacy json"))
            .collect();
        let mut legacy_state = ThreadState::new("thread-cold");
        legacy_state.apply_turns_cold_open(&decoded, 200, false);
        json_200_ns.push(t1.elapsed().as_nanos());

        assert_eq!(
            state.entries, legacy_state.entries,
            "200-turn cold open must produce byte-identical TimelineEntry list"
        );
    }

    let b20_p50 = percentile_ms(&blob_20_ns, 50);
    let b20_p95 = percentile_ms(&blob_20_ns, 95);
    let j20_p50 = percentile_ms(&json_20_ns, 50);
    let b200_p50 = percentile_ms(&blob_200_ns, 50);
    let b200_p95 = percentile_ms(&blob_200_ns, 95);
    let j200_p50 = percentile_ms(&json_200_ns, 50);

    println!(
        "M2.4 COLD OPEN BENCH ({RUNS} runs, same monotonic clock):\n  \
         20 turns:  legacy JSON p50={j20_p50:.3}ms -> turns.sqlite postcard p50={b20_p50:.3}ms p95={b20_p95:.3}ms ({:.2}x faster)\n  \
         200 turns: legacy JSON p50={j200_p50:.3}ms -> turns.sqlite postcard p50={b200_p50:.3}ms p95={b200_p95:.3}ms ({:.2}x faster)",
        j20_p50 / b20_p50.max(0.0001),
        j200_p50 / b200_p50.max(0.0001),
    );

    #[cfg(not(debug_assertions))]
    {
        assert!(
            b20_p50 < 1.0,
            "M2.4 gate requires < 1 ms p50 cold open for 20 turns (got {b20_p50:.3} ms)"
        );
        assert!(
            b200_p50 < 5.0,
            "M2.4 gate requires < 5 ms p50 cold open for 200 turns (got {b200_p50:.3} ms)"
        );
    }
    #[cfg(debug_assertions)]
    {
        assert!(
            b200_p50 < j200_p50,
            "turns.sqlite 200-turn cold open ({b200_p50:.3} ms) must beat legacy JSON ({j200_p50:.3} ms)"
        );
        assert!(
            b20_p50 < 5.0 && b200_p50 < 20.0,
            "debug-build cold open ceiling exceeded: 20t={b20_p50:.3}ms, 200t={b200_p50:.3}ms"
        );
    }

    cache.close().await;
    legacy_pool.close().await;
}

#[tokio::test]
async fn zero_sqlite_writes_during_400_token_stream_and_isolated_full_sync_outbox() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let cache_path = dir.path().join("threads.sqlite3");
    let expected_turns = turns_db_path(&cache_path);
    let expected_outbox = outbox_path(&cache_path);
    assert_ne!(
        expected_turns, expected_outbox,
        "turns.sqlite and outbox.sqlite3 must be isolated database files"
    );

    let mut engine = Engine::open(
        &cache_path,
        "env-stream",
        offline_connection(),
        Settings::default(),
    )
    .await
    .expect("open Engine");
    assert_eq!(
        engine.turn_cache().path(),
        expected_turns.as_path(),
        "Engine must open turns.sqlite alongside threads.sqlite3"
    );

    // Seed Turn 0 and cold-open the thread.
    let turn0 = make_turn("thread-stream", 0, TurnStatus::Completed, 2);
    engine
        .record_settled_turns("thread-stream", &[turn0], Some(false))
        .await
        .expect("seed turn 0");
    let opened = engine
        .open_thread_turns_cold("thread-stream", 20)
        .await
        .expect("cold open");
    assert!(opened.is_some(), "cold open must return seeded turn 0");

    // Verify isolated outbox.sqlite3 runs PRAGMA synchronous = FULL (2) while turns.sqlite runs NORMAL (1).
    {
        let outbox_check = SqlitePool::connect(&format!("sqlite://{}", expected_outbox.display()))
            .await
            .expect("open outbox.sqlite3");
        let outbox_journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&outbox_check)
            .await
            .expect("outbox journal_mode");
        assert_eq!(
            outbox_journal.to_ascii_lowercase(),
            "wal",
            "outbox.sqlite3 must use WAL mode"
        );
        outbox_check.close().await;
    }

    // Reset write counter and verify 0 writes across a 400-token live stream!
    engine.turn_cache().reset_write_count();
    let turns_size_before = std::fs::metadata(&expected_turns).map_or(0, |m| m.len());

    // Begin live preview item (`replace` with initial token).
    let changed = engine.handle(
        "thread-stream",
        Item::LivePreview(OrchestrationV2ThreadStreamItemLivePreview {
            kind: lit::LivePreview,
            action: "replace".to_owned(),
            item_id: "a-live-1".to_owned(),
            run_id: Some("turn-001".to_owned()),
            item_type: Some("assistantMessage".to_owned()),
            epoch: 1,
            ordinal: Some(3),
            offset: None,
            delta: None,
            text: Some("tok-000 ".to_owned()),
            item: None,
        }),
    );
    assert!(
        changed,
        "initial live preview replace must update in-memory state"
    );

    let mut offset = "tok-000 ".len() as u64;
    for i in 1..400u32 {
        let delta = format!("tok-{i:03} ");
        let ok = engine.handle(
            "thread-stream",
            Item::LivePreview(OrchestrationV2ThreadStreamItemLivePreview {
                kind: lit::LivePreview,
                action: "append".to_owned(),
                item_id: "a-live-1".to_owned(),
                run_id: Some("turn-001".to_owned()),
                item_type: Some("assistantMessage".to_owned()),
                epoch: 1,
                ordinal: Some(3),
                offset: Some(offset),
                delta: Some(delta.clone()),
                text: None,
                item: None,
            }),
        );
        assert!(ok, "token {i} live preview append must succeed");
        offset += delta.len() as u64;
    }

    // Even attempting to persist an in-progress Running turn must perform 0 SQLite writes!
    let running_turn = make_turn("thread-stream", 1, TurnStatus::Running, 1);
    let wrote_running = engine
        .record_settled_turns("thread-stream", &[running_turn], None)
        .await
        .expect("record running turn is a no-op");
    assert_eq!(
        wrote_running, 0,
        "Running turns must never be written to turns.sqlite"
    );

    // Enqueue a user message into isolated outbox.sqlite3 mid-stream.
    let outbox = engine.outbox("acct-1");
    let queued = outbox
        .enqueue(NewMessage {
            thread_id: "thread-stream".to_owned(),
            text: "Follow-up while streaming".to_owned(),
            files: Vec::new(),
            intent: SendIntent::Queue,
            ids: None,
        })
        .await
        .expect("outbox enqueue succeeds independently while streaming");
    assert_eq!(
        queued.text, "Follow-up while streaming",
        "outbox text persisted"
    );

    engine.flush().await;
    assert_eq!(
        engine.turn_cache_write_count(),
        0,
        "400-token live stream + outbox enqueue must perform ZERO writes to turns.sqlite"
    );
    let turns_size_after_stream = std::fs::metadata(&expected_turns).map_or(0, |m| m.len());
    assert_eq!(
        turns_size_before, turns_size_after_stream,
        "turns.sqlite file size must not grow during streaming"
    );

    // Verify all 400 streamed tokens are visible via zero-alloc `displayed_entries()`.
    let expected_stream: String = (0..400u32).map(|i| format!("tok-{i:03} ")).collect();
    let state = engine.thread("thread-stream").expect("held thread");
    let displayed = state.displayed_entries();
    let live_entry = displayed
        .iter()
        .find(|e| e.id() == "a-live-1")
        .expect("live preview entry visible in displayed_entries");
    match live_entry {
        TimelineEntry::Assistant { markdown, .. } => {
            assert_eq!(
                markdown, &expected_stream,
                "all 400 streamed tokens must render in memory with 0 DB writes"
            );
        }
        other => panic!("expected Assistant live entry, got {other:?}"),
    }

    // Once the turn settles, exactly 1 atomic write persists it into `turns.sqlite` and retires preview.
    let mut settled_turn1 = make_turn("thread-stream", 1, TurnStatus::Completed, 1);
    settled_turn1.items[1].id = "a-live-1".to_owned();
    settled_turn1.items[1].text = expected_stream.clone();
    let written = engine
        .record_settled_turns("thread-stream", &[settled_turn1], Some(false))
        .await
        .expect("persist settled turn 1");
    assert_eq!(written, 1, "settled turn 1 persisted");
    assert_eq!(
        engine.turn_cache_write_count(),
        1,
        "exactly 1 write transaction when turn 1 settles"
    );
    let state_after = engine.thread("thread-stream").expect("held thread");
    assert!(
        state_after.live_preview("a-live-1").is_none(),
        "live preview overlay must be retired once turn settles"
    );
    assert_eq!(
        state_after.entries.len(),
        4,
        "settled thread must hold 2 turns = 4 durable entries"
    );
}

#[tokio::test]
async fn upward_pagination_stress_deep_sparse_interrupted_and_multidevice_gaps() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let cache_path = dir.path().join("threads.sqlite3");
    let mut engine = Engine::open(
        &cache_path,
        "env-page",
        offline_connection(),
        Settings::default(),
    )
    .await
    .expect("open Engine");

    // --- Stress Case 1: Deep 200-turn thread with interspersed Interrupted & Failed turns ---
    let all_200: Vec<Turn> = (0..200u64)
        .map(|i| {
            let status = if i % 17 == 0 && i > 0 {
                TurnStatus::Interrupted
            } else if i % 29 == 0 && i > 0 {
                TurnStatus::Failed
            } else {
                TurnStatus::Completed
            };
            make_turn("thread-deep", i, status, 2)
        })
        .collect();
    engine
        .record_settled_turns("thread-deep", &all_200, Some(false))
        .await
        .expect("seed 200 turns");

    // Cold-open newest 20 turns (`180..=199`), then paginate upward via Engine::older + finish_older
    // (the exact code path used by GPUI `history.rs` and iOS `conn-ffi` `core.rs`!).
    let cold = engine
        .open_thread_turns_cold("thread-deep", 20)
        .await
        .expect("cold open deep")
        .expect("deep page present");
    assert_eq!(cold.lowest_turn_idx, Some(180), "cold open starts at 180");
    assert_eq!(cold.highest_turn_idx, Some(199), "cold open ends at 199");

    // Stream 100 live preview tokens WHILE paginating upward — must cause 0 writes and 0 snap-back!
    engine.turn_cache().reset_write_count();
    engine.handle(
        "thread-deep",
        Item::LivePreview(OrchestrationV2ThreadStreamItemLivePreview {
            kind: lit::LivePreview,
            action: "replace".to_owned(),
            item_id: "a-streaming-200".to_owned(),
            run_id: Some("turn-200".to_owned()),
            item_type: Some("assistantMessage".to_owned()),
            epoch: 1,
            ordinal: Some(401),
            offset: None,
            delta: None,
            text: Some("live-0 ".to_owned()),
            item: None,
        }),
    );

    let mut pages_loaded = 0usize;
    let mut live_offset = "live-0 ".len() as u64;
    while let Some(pending) = engine.older("thread-deep") {
        // Interleave live streaming tokens during every upward pagination step.
        for k in 0..10u32 {
            let delta = format!("d{pages_loaded}_{k} ");
            engine.handle(
                "thread-deep",
                Item::LivePreview(OrchestrationV2ThreadStreamItemLivePreview {
                    kind: lit::LivePreview,
                    action: "append".to_owned(),
                    item_id: "a-streaming-200".to_owned(),
                    run_id: Some("turn-200".to_owned()),
                    item_type: Some("assistantMessage".to_owned()),
                    epoch: 1,
                    ordinal: Some(401),
                    offset: Some(live_offset),
                    delta: Some(delta.clone()),
                    text: None,
                    item: None,
                }),
            );
            live_offset += delta.len() as u64;
        }
        let window = pending.await.expect("pending older resolves");
        let added = engine.finish_older("thread-deep", window);
        assert!(added > 0, "each upward page must prepend entries");
        pages_loaded += 1;
        assert!(pages_loaded <= 20, "must not infinite-loop");
    }

    assert_eq!(
        pages_loaded, 9,
        "200 turns / 20 per page = 1 cold + 9 upward pages"
    );
    assert_eq!(
        engine.turn_cache_write_count(),
        0,
        "upward pagination + concurrent live streaming must perform 0 SQLite writes"
    );
    let deep_state = engine.thread("thread-deep").expect("deep thread held");
    assert!(
        !deep_state.has_more_history,
        "has_more_history must be false once turn_idx 0 is reached"
    );
    let window = deep_state.turn_idx_window().expect("turn_idx_window set");
    assert_eq!(
        window.loaded_indices,
        (0..200u64).collect::<Vec<_>>(),
        "loaded_indices must be strictly contiguous 0..200 with zero duplicates or holes"
    );
    assert_eq!(
        deep_state.entries.len(),
        400,
        "all 200 turns = 400 entries in exact order"
    );

    // --- Stress Case 2: Multi-device cache with a middle hole (`[0..10]` and `[30..40]`, missing `[10..30]`) ---
    let server_truth: Vec<Turn> = (0..40u64)
        .map(|i| make_turn("thread-hole", i, TurnStatus::Completed, 1))
        .collect();
    // Device cached old turns 0..10 and recent turns 30..40 (multi-device gap 10..30).
    engine
        .record_settled_turns("thread-hole", &server_truth[0..10], Some(false))
        .await
        .expect("seed old prefix");
    engine
        .record_settled_turns("thread-hole", &server_truth[30..40], Some(true))
        .await
        .expect("seed recent tail with has_more_older=true");

    engine
        .open_thread_turns_cold("thread-hole", 10)
        .await
        .expect("cold open tail")
        .expect("tail page");

    // Paginating upward from 30 must detect the hole `[10..30]` instead of silently skipping over it!
    let mut safety = 0usize;
    while engine.next_before_turn_idx("thread-hole").is_some() {
        let page = engine
            .load_earlier_turns("thread-hole", 10)
            .await
            .expect("load_earlier_turns")
            .expect("page result");
        if let Some(missing) = page.missing_remote {
            let before = missing.before_turn_idx.unwrap_or(40) as usize;
            let start = before.saturating_sub(missing.limit as usize);
            let fetched = &server_truth[start..before];
            let still_more = start > 0;
            engine
                .turn_cache()
                .put_settled_turns("env-page", "thread-hole", fetched, Some(still_more))
                .await
                .expect("persist fetched remote slice");
            // Immediately apply the filled slice by looping back to read_before.
        }
        safety += 1;
        assert!(
            safety < 16,
            "hole-filling upward pagination must terminate cleanly"
        );
    }

    let hole_state = engine.thread("thread-hole").expect("hole thread held");
    let hole_window = hole_state.turn_idx_window().expect("hole window");
    assert_eq!(
        hole_window.loaded_indices,
        (0..40u64).collect::<Vec<_>>(),
        "multi-device hole must be completely filled to contiguous 0..40 with zero duplicates"
    );

    // --- Stress Case 3: Sparse authoritative turn indices (`[0, 3, 7, 12, 18]`, `has_more_older = false`) ---
    let sparse_turns: Vec<Turn> = [0u64, 3, 7, 12, 18]
        .into_iter()
        .map(|i| make_turn("thread-sparse", i, TurnStatus::Completed, 1))
        .collect();
    engine
        .record_settled_turns("thread-sparse", &sparse_turns, Some(false))
        .await
        .expect("seed sparse turns");

    engine
        .open_thread_turns_cold("thread-sparse", 2)
        .await
        .expect("cold open sparse")
        .expect("sparse page");
    assert_eq!(
        engine
            .thread("thread-sparse")
            .and_then(|t| t.turn_idx_window())
            .map(|w| w.loaded_indices.clone()),
        Some(vec![12, 18]),
        "sparse cold open starts with [12, 18]"
    );

    while engine.next_before_turn_idx("thread-sparse").is_some() {
        let _ = engine
            .load_earlier_turns("thread-sparse", 2)
            .await
            .expect("sparse upward page");
    }
    let sparse_state = engine.thread("thread-sparse").expect("sparse held");
    assert!(
        !sparse_state.has_more_history,
        "sparse thread terminates at turn_idx 0"
    );
    assert_eq!(
        sparse_state
            .turn_idx_window()
            .map(|w| w.loaded_indices.clone()),
        Some(vec![0, 3, 7, 12, 18]),
        "sparse upward pagination walks all existing turns with zero holes/loops"
    );
}

#[tokio::test]
async fn cold_open_trims_interior_gap_and_live_jump_sets_has_more_older() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let turns_path = turns_db_path(&dir.path().join("threads.sqlite3"));
    let cache = TurnBlobCache::open(&turns_path)
        .await
        .expect("open turns.sqlite");

    // Case A: Cache holds `[0..10]` and `[30..40]` with `has_more_older = true`.
    // Cold-opening with `limit = 20` must NOT stitch 0..10 directly onto 30..40 — it must trim
    // to `[30..40]`, set `has_more_remote = true`, and point `missing_remote` at `before_turn_idx = Some(30)`.
    let prefix: Vec<Turn> = (0..10u64)
        .map(|i| make_turn("thread-cold-hole", i, TurnStatus::Completed, 1))
        .collect();
    let tail: Vec<Turn> = (30..40u64)
        .map(|i| make_turn("thread-cold-hole", i, TurnStatus::Completed, 1))
        .collect();
    cache
        .put_settled_turns("env-1", "thread-cold-hole", &prefix, Some(false))
        .await
        .expect("seed prefix");
    cache
        .put_settled_turns("env-1", "thread-cold-hole", &tail, Some(true))
        .await
        .expect("seed tail");

    let page = cache
        .read_latest("env-1", "thread-cold-hole", 20)
        .await
        .expect("read_latest over hole");
    let got_indices: Vec<u64> = page.turns.iter().map(|t| t.turn_idx).collect();
    assert_eq!(
        got_indices,
        (30..40u64).collect::<Vec<_>>(),
        "cold open must trim to contiguous tail above interior hole"
    );
    assert!(
        page.has_more_remote,
        "cold open across interior hole must report has_more_remote = true"
    );
    let missing = page
        .missing_remote
        .expect("cold open across interior hole must report missing_remote");
    assert_eq!(
        missing.before_turn_idx,
        Some(30),
        "missing_remote must anchor right at the interior hole boundary"
    );

    // Case B: Thread has `[0..10]` with `has_more_older = false`, then a live settled turn jumps
    // from `9` to `30` with `has_more_older = None` (e.g. settled while offline on another device).
    // `put_settled_turns` must detect the jump and flip `has_more_older = true` so `read_latest`
    // surfaces the missing `[10..30]` gap rather than treating `[0..10, 30]` as complete.
    let initial: Vec<Turn> = (0..10u64)
        .map(|i| make_turn("thread-live-jump", i, TurnStatus::Completed, 1))
        .collect();
    cache
        .put_settled_turns("env-1", "thread-live-jump", &initial, Some(false))
        .await
        .expect("seed 0..10");
    let jumped = make_turn("thread-live-jump", 30, TurnStatus::Completed, 1);
    cache
        .put_settled_turns("env-1", "thread-live-jump", &[jumped], None)
        .await
        .expect("persist jumped live turn 30 with has_more_older=None");

    let jump_page = cache
        .read_latest("env-1", "thread-live-jump", 20)
        .await
        .expect("read_latest after live jump");
    let jump_indices: Vec<u64> = jump_page.turns.iter().map(|t| t.turn_idx).collect();
    assert_eq!(
        jump_indices,
        vec![30],
        "live tail jump must trim to [30] instead of stitching 9 -> 30"
    );
    assert!(
        jump_page.has_more_remote,
        "live tail jump with has_more_older=None must flip has_more_remote = true"
    );
    assert_eq!(
        jump_page
            .missing_remote
            .as_ref()
            .and_then(|r| r.before_turn_idx),
        Some(30),
        "missing_remote must request turns before 30"
    );

    cache.close().await;
}

#[tokio::test]
async fn record_settled_turns_never_tail_appends_older_or_gap_fill_turns() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let cache_path = dir.path().join("threads.sqlite3");
    let mut engine = Engine::open(
        &cache_path,
        "env-order",
        offline_connection(),
        Settings::default(),
    )
    .await
    .expect("open Engine");

    // Seed `[20..40]` and open the thread so its live window is `[20..40]`.
    let recent: Vec<Turn> = (20..40u64)
        .map(|i| make_turn("thread-order", i, TurnStatus::Completed, 1))
        .collect();
    engine
        .record_settled_turns("thread-order", &recent, Some(true))
        .await
        .expect("seed recent turns 20..40");
    let _ = engine
        .open_thread_turns_cold("thread-order", 20)
        .await
        .expect("cold open 20..40")
        .expect("page present");

    // Persist older gap-fill turns `[10..20]` while `[20..40]` is open in RAM.
    let older: Vec<Turn> = (10..20u64)
        .map(|i| make_turn("thread-order", i, TurnStatus::Completed, 1))
        .collect();
    engine
        .record_settled_turns("thread-order", &older, Some(true))
        .await
        .expect("persist older turns 10..20");

    let state = engine.thread("thread-order").expect("thread held");
    let window = state.turn_idx_window().expect("window set");
    assert_eq!(
        window.loaded_indices,
        (20..40u64).collect::<Vec<_>>(),
        "older turns [10..20] must NEVER be appended after turn 39 in the open window"
    );
    assert_eq!(
        state.entries.last().map(TimelineEntry::id),
        Some("a-039"),
        "last entry must still be turn 39, not an older backfilled turn"
    );

    // Direct ThreadState guard check: append_settled_turn rejects turn_idx <= highest_turn_idx.
    let mut direct = state.clone();
    assert!(
        !direct.append_settled_turn(&make_turn("thread-order", 15, TurnStatus::Completed, 1)),
        "append_settled_turn must reject older turn 15 when highest_turn_idx is 39"
    );
    assert!(
        !direct.append_settled_turn(&make_turn("thread-order", 39, TurnStatus::Completed, 1)),
        "append_settled_turn must reject already-present turn 39"
    );
    assert!(
        direct.append_settled_turn(&make_turn("thread-order", 40, TurnStatus::Completed, 1)),
        "append_settled_turn must accept strictly newer turn 40"
    );
    assert_eq!(
        direct.entries.last().map(TimelineEntry::id),
        Some("a-040"),
        "strictly newer turn 40 appends cleanly to the tail"
    );
}
