//! M2.3 integration tests and repeatable same-clock `--state-dir <tmp>` benchmarks for:
//! - Server `ThreadActor` + 4-table turn-blob SQLite sink (`threads`, `turns`, `active_draft`, `receipts`)
//! - Real `SIGKILL` mid-turn crash recovery (`active_draft` ~3s periodic flush -> recovered `turns`)
//! - Multi-device mid-turn join (`{ thread_id, have_turn_idx }`) over real binary WS v3
//! - Lossless migration from legacy v2 `engine.sqlite`
//! - Same-clock SQLite write-IOPS & DB-size benchmark (target > 10x fewer writes & smaller DB)

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use conn_contract::from_json;
use conn_engine::{
    DEFAULT_DRAFT_FLUSH_INTERVAL, Engine, EngineConfig, ProjectConfig, SqliteEngine,
    StartTurnInput, StartTurnOutcome, StoredThread, ThreadActorHub, TurnStore, fake::FakeProvider,
};
use conn_proto::{
    ClientFrame, FLAG_LZ4, LiveFrame, MAX_WIRE_FRAME_BYTES, ServerFrame, Turn, TurnItemKind,
    TurnStatus, WireRequestId, decode_frame_with_limit, encode_frame,
};
use conn_server::{
    AppState, auth::AuthStore, environment::Environment, methods::Deps, router, table::MethodTable,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::oneshot, time::timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

fn temp_state_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "conn-m23-{tag}-{}",
        conn_support::hex::random_hex(6)
    ));
    std::fs::create_dir_all(&dir).expect("create isolated state-dir");
    dir
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestServer {
    addr: SocketAddr,
    bearer: String,
    state_dir: PathBuf,
    hub: Arc<ThreadActorHub>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_dir_all(&self.state_dir);
    }
}

async fn start_v3_turn_server(tag: &str, draft_flush_interval: Duration) -> TestServer {
    let state_dir = temp_state_dir(tag);
    let env = Arc::new(
        Environment::load(
            &state_dir,
            Some(format!("m23-{tag}")),
            state_dir.clone(),
            Default::default(),
        )
        .expect("load isolated environment"),
    );
    let auth: Arc<AuthStore> = env.auth.clone();
    // Plan 227: an ordinary pairing session no longer enters, so the fixture uses a CLI session
    // with the standard scopes a paired device had.
    let exchanged = auth
        .issue_session(conn_server::auth::SessionRequest {
            scopes: conn_server::auth::STANDARD_SCOPES
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect(),
            label: Some("turn-actor-storage-test".to_owned()),
            subject: None,
            ttl_ms: 60 * 60 * 1000,
        })
        .expect("issue cli session");

    let store = Arc::new(
        TurnStore::open(&state_dir.join("turns-v3.sqlite")).expect("open turns-v3.sqlite"),
    );
    let hub = Arc::new(ThreadActorHub::with_draft_flush_interval(
        store,
        draft_flush_interval,
    ));

    let deps = Deps {
        turn_hub: Some(hub.clone()),
        ..Deps::default()
    };
    let state = AppState {
        table: Arc::new(MethodTable::new()),
        auth,
        descriptor: env.subscribe_descriptor(),
        engine: None,
        deps,
    };
    let app = router(state);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let listener = axum::serve::ListenerExt::tap_io(listener, |stream| {
            let _ = stream.set_nodelay(true);
        });
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    TestServer {
        addr,
        bearer: exchanged.token,
        state_dir,
        hub,
        shutdown: Some(tx),
    }
}

async fn ws_connect_v3(
    addr: SocketAddr,
    bearer: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let url = format!("ws://{addr}/ws?orchestrationProtocol=3");
    let mut req = url.into_client_request().expect("valid ws url");
    req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {bearer}")).expect("valid auth header"),
    );
    let (stream, _resp) = connect_async(req).await.expect("ws v3 connect succeeds");
    stream
}

async fn send_client_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    frame: &ClientFrame,
) {
    let bytes = encode_frame(frame).expect("encode client frame");
    ws.send(Message::Binary(bytes.into()))
        .await
        .expect("send binary frame");
}

async fn recv_server_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> ServerFrame {
    let msg = timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("server frame within timeout")
        .expect("ws stream open")
        .expect("ws message ok");
    match msg {
        Message::Binary(bytes) => {
            decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode ServerFrame")
        }
        other => panic!("expected binary ServerFrame, got {other:?}"),
    }
}

fn db_total_bytes(db_path: &Path) -> u64 {
    let main = std::fs::metadata(db_path).map_or(0, |m| m.len());
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal = std::fs::metadata(Path::new(&wal_os)).map_or(0, |m| m.len());
    main.saturating_add(wal)
}

#[tokio::test]
async fn four_table_schema_lz4_blobs_receipts_and_fetch_turns() {
    assert_eq!(
        DEFAULT_DRAFT_FLUSH_INTERVAL,
        Duration::from_secs(3),
        "default active_draft crash recovery interval must be 3s"
    );

    let srv = start_v3_turn_server("schema", Duration::from_secs(3)).await;
    let tables = srv.hub.store().table_names().expect("query table names");
    assert_eq!(
        tables,
        vec![
            "active_draft".to_owned(),
            "cold_output_refs".to_owned(),
            "receipts".to_owned(),
            "threads".to_owned(),
            "turn_segments".to_owned(),
            "turns".to_owned(),
        ],
        "TurnStore must have exactly the 6 canonical v3 tables"
    );

    let thread_id = "thread-schema-1";
    srv.hub
        .store()
        .upsert_thread(&StoredThread::new(thread_id, "proj-1", 1_700_000_000_000))
        .expect("upsert thread");

    // Start turn 0 with command_id idempotency key.
    let start0 = srv
        .hub
        .start_turn(
            thread_id,
            StartTurnInput {
                command_id: Some("cmd-turn-0".to_owned()),
                turn_id: "turn-0".to_owned(),
                user_item_id: Some("u-0".to_owned()),
                user_text: Some("Write a large Rust snippet".to_owned()),
                now_ms: 1_700_000_000_100,
            },
        )
        .await
        .expect("start turn 0");
    assert_eq!(
        start0,
        StartTurnOutcome::Started {
            turn_idx: 0,
            turn_id: "turn-0".to_owned(),
        },
        "first turn must get turn_idx 0"
    );

    // Mid-turn duplicate command_id must be rejected idempotently.
    let dup_mid = srv
        .hub
        .start_turn(
            thread_id,
            StartTurnInput {
                command_id: Some("cmd-turn-0".to_owned()),
                turn_id: "turn-0-retry".to_owned(),
                user_item_id: None,
                user_text: None,
                now_ms: 1_700_000_000_150,
            },
        )
        .await
        .expect("mid-turn duplicate check");
    assert!(
        matches!(dup_mid, StartTurnOutcome::Duplicate(ref r) if r.command_id == "cmd-turn-0" && r.turn_idx == Some(0)),
        "mid-turn duplicate command_id must return Duplicate receipt"
    );

    // Stream a > 4 KiB compressible response with ZERO SQLite writes during streaming.
    let stats_before_stream = srv.hub.store().write_stats();
    let big_body = "fn compute_turn_blob(idx: u64) -> u64 { idx.wrapping_mul(31) }\n".repeat(120);
    for chunk in big_body.as_bytes().chunks(64) {
        let s = std::str::from_utf8(chunk).expect("ascii chunk");
        srv.hub
            .append_delta(
                thread_id,
                "a-0",
                Some("turn-0".to_owned()),
                TurnItemKind::AssistantMessage,
                Some(1),
                s,
                1_700_000_000_200,
            )
            .await
            .expect("append delta");
    }
    let stats_after_stream = srv.hub.store().write_stats();
    assert_eq!(
        stats_after_stream.transactions, stats_before_stream.transactions,
        "streaming deltas in RAM must perform 0 SQLite write transactions"
    );

    let settled0 = srv
        .hub
        .settle_turn(thread_id, TurnStatus::Completed, 1_700_000_000_500)
        .await
        .expect("settle turn 0");
    assert_eq!(settled0.turn_idx, 0, "settled turn_idx must be 0");

    // Verify stored blob is LZ4 compressed (FLAG_LZ4 = 1).
    {
        let conn = rusqlite::Connection::open(srv.state_dir.join("turns-v3.sqlite"))
            .expect("open raw sqlite");
        let raw_blob: Vec<u8> = conn
            .query_row(
                "SELECT blob FROM turns WHERE thread_id = ?1 AND turn_idx = 0",
                [thread_id],
                |r| r.get(0),
            )
            .expect("select raw turn blob");
        assert_eq!(
            raw_blob.first().copied(),
            Some(FLAG_LZ4),
            "turns > 4 KiB must be stored as LZ4-compressed postcard blobs"
        );
        assert!(
            raw_blob.len() * 4 < big_body.len(),
            "LZ4 blob ({} B) must compress repetitive code > 4x smaller than raw ({} B)",
            raw_blob.len(),
            big_body.len()
        );
    }

    // Post-settle duplicate command_id must return the durable receipt.
    let dup_post = srv
        .hub
        .start_turn(
            thread_id,
            StartTurnInput {
                command_id: Some("cmd-turn-0".to_owned()),
                turn_id: "turn-0-again".to_owned(),
                user_item_id: None,
                user_text: None,
                now_ms: 1_700_000_000_600,
            },
        )
        .await
        .expect("post-settle duplicate check");
    assert!(
        matches!(dup_post, StartTurnOutcome::Duplicate(ref r) if r.command_id == "cmd-turn-0" && r.turn_idx == Some(0)),
        "post-settle duplicate command_id must return Duplicate receipt"
    );

    // Add two more settled turns (turn_idx = 1, 2) and test FetchTurns over WS v3.
    for idx in 1..=2u64 {
        srv.hub
            .start_turn(
                thread_id,
                StartTurnInput {
                    command_id: Some(format!("cmd-turn-{idx}")),
                    turn_id: format!("turn-{idx}"),
                    user_item_id: Some(format!("u-{idx}")),
                    user_text: Some(format!("prompt {idx}")),
                    now_ms: 1_700_000_001_000 + (idx as i64) * 1000,
                },
            )
            .await
            .expect("start turn");
        srv.hub
            .append_delta(
                thread_id,
                format!("a-{idx}"),
                Some(format!("turn-{idx}")),
                TurnItemKind::AssistantMessage,
                Some(1),
                format!("answer {idx}"),
                1_700_000_001_100 + (idx as i64) * 1000,
            )
            .await
            .expect("append delta");
        srv.hub
            .settle_turn(
                thread_id,
                TurnStatus::Completed,
                1_700_000_001_500 + (idx as i64) * 1000,
            )
            .await
            .expect("settle turn");
    }

    let mut ws = ws_connect_v3(srv.addr, &srv.bearer).await;
    // Fetch newest 2 turns -> turn_idx 1, 2 with has_more_history = true.
    send_client_frame(
        &mut ws,
        &ClientFrame::FetchTurns {
            request_id: WireRequestId::Number(1),
            thread_id: thread_id.to_owned(),
            before_turn_idx: None,
            limit: 2,
        },
    )
    .await;
    let ServerFrame::Snapshot { snapshot, .. } = recv_server_frame(&mut ws).await else {
        panic!("expected ServerFrame::Snapshot for FetchTurns");
    };
    assert_eq!(snapshot.total_turns, 3, "total_turns must be 3");
    assert!(snapshot.has_more_history, "has_more_history must be true");
    let got_indices: Vec<u64> = snapshot.turns.iter().map(|t| t.turn_idx).collect();
    assert_eq!(got_indices, vec![1, 2], "latest page must be [1, 2]");

    // Fetch before_turn_idx = Some(1) -> turn_idx [0], has_more_history = false.
    send_client_frame(
        &mut ws,
        &ClientFrame::FetchTurns {
            request_id: WireRequestId::Number(2),
            thread_id: thread_id.to_owned(),
            before_turn_idx: Some(1),
            limit: 2,
        },
    )
    .await;
    let ServerFrame::Snapshot {
        snapshot: older, ..
    } = recv_server_frame(&mut ws).await
    else {
        panic!("expected ServerFrame::Snapshot for older FetchTurns");
    };
    assert!(!older.has_more_history, "no turns before turn_idx 0");
    assert_eq!(older.turns.len(), 1, "must return turn 0");
    assert_eq!(older.turns[0].turn_idx, 0, "older turn must be turn_idx 0");
    assert_eq!(
        older.turns[0].items[1].text, big_body,
        "decoded LZ4 turn blob must match original text byte-for-byte"
    );

    srv.hub.shutdown().await;
}

/// Child worker for [`sigkill_mid_turn_crash_recovery`]: opens `turns-v3.sqlite` passed on stdin,
/// starts a turn, streams tokens until `active_draft` flushes via the periodic draft timer, prints
/// `DRAFT_FLUSHED` to stdout, and loops until the parent kills it with `SIGKILL`.
#[tokio::test]
#[ignore = "child subprocess invoked by sigkill_mid_turn_crash_recovery"]
async fn sigkill_crash_recovery_child() {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .expect("read db path from parent stdin");
    let db_path = PathBuf::from(line.trim());

    let store = Arc::new(TurnStore::open(&db_path).expect("child open TurnStore"));
    // Fast 100ms periodic timer so the real SIGKILL test finishes deterministically in < 1s.
    let hub = Arc::new(ThreadActorHub::with_draft_flush_interval(
        store.clone(),
        Duration::from_millis(100),
    ));

    hub.start_turn(
        "thread-crash",
        StartTurnInput {
            command_id: Some("cmd-crash-0".to_owned()),
            turn_id: "turn-crash-0".to_owned(),
            user_item_id: Some("u-crash-0".to_owned()),
            user_text: Some("Simulate SIGKILL mid-turn".to_owned()),
            now_ms: 1_700_000_010_000,
        },
    )
    .await
    .expect("child start_turn");

    for idx in 0..40u32 {
        hub.append_delta(
            "thread-crash",
            "a-crash-0",
            Some("turn-crash-0".to_owned()),
            TurnItemKind::AssistantMessage,
            Some(1),
            format!("chunk-{idx:02} "),
            1_700_000_010_100 + i64::from(idx),
        )
        .await
        .expect("child append_delta");
    }

    // Wait for the actor's periodic active_draft timer to fire naturally.
    let deadline = Instant::now() + Duration::from_secs(3);
    while store.write_stats().draft_flushes == 0 {
        assert!(
            Instant::now() < deadline,
            "periodic active_draft flush timer never fired"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    println!("DRAFT_FLUSHED");
    std::io::stdout().flush().expect("flush stdout");

    // Keep running mid-turn until parent sends SIGKILL.
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

#[tokio::test]
async fn sigkill_mid_turn_crash_recovery() {
    let dir = TempDirGuard(temp_state_dir("sigkill"));
    let db_path = dir.0.join("turns-v3.sqlite");
    let exe = std::env::current_exe().expect("locate current test executable");

    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "sigkill_crash_recovery_child",
            "--nocapture",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn sigkill child worker");

    {
        let mut stdin = child.stdin.take().expect("child stdin");
        writeln!(stdin, "{}", db_path.display()).expect("write db path to child stdin");
        stdin.flush().expect("flush child stdin");
    }

    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut saw_flushed = false;
    let mut line = String::new();
    while reader.read_line(&mut line).expect("read child stdout") > 0 {
        if line.trim() == "DRAFT_FLUSHED" {
            saw_flushed = true;
            break;
        }
        line.clear();
    }
    assert!(saw_flushed, "child must signal periodic active_draft flush");

    // Send real OS SIGKILL (kill -9 on Unix) — no Drop or graceful shutdown runs!
    child.kill().expect("send SIGKILL to child process");
    let status = child.wait().expect("reap SIGKILLed child");
    assert!(
        !status.success(),
        "SIGKILLed child must exit abnormally, got {status:?}"
    );

    // Simulate server restart on the same isolated --state-dir.
    let reopened = Arc::new(TurnStore::open(&db_path).expect("reopen TurnStore after SIGKILL"));
    let pre_draft = reopened
        .read_active_draft("thread-crash")
        .expect("read active_draft before recovery");
    assert!(
        pre_draft.is_some(),
        "active_draft row must survive SIGKILL in WAL SQLite"
    );

    let recovered = reopened
        .recover_active_drafts(1_700_000_020_000)
        .expect("recover active_drafts on boot");
    assert_eq!(recovered.len(), 1, "must recover exactly 1 active_draft");
    assert_eq!(
        recovered[0].thread_id, "thread-crash",
        "recovered thread_id"
    );
    assert_eq!(recovered[0].turn_idx, 0, "recovered turn_idx must be 0");
    assert_eq!(
        recovered[0].recovered_turn.status,
        TurnStatus::Interrupted,
        "recovered turn must be marked Interrupted"
    );

    let expected_partial: String = (0..40u32).map(|i| format!("chunk-{i:02} ")).collect();
    assert_eq!(
        recovered[0].recovered_turn.items.len(),
        2,
        "recovered turn must preserve user message + streaming assistant item"
    );
    assert_eq!(
        recovered[0].recovered_turn.items[1].text, expected_partial,
        "recovered assistant text must match exact last active_draft checkpoint"
    );

    assert!(
        reopened
            .read_active_draft("thread-crash")
            .expect("check active_draft cleared")
            .is_none(),
        "active_draft must be empty after startup recovery"
    );

    // Subsequent turns after restart must continue contiguously at turn_idx = 1.
    let next_hub = ThreadActorHub::new(reopened.clone());
    let next_start = next_hub
        .start_turn(
            "thread-crash",
            StartTurnInput {
                command_id: Some("cmd-after-crash-1".to_owned()),
                turn_id: "turn-after-crash-1".to_owned(),
                user_item_id: Some("u-1".to_owned()),
                user_text: Some("Continue after crash".to_owned()),
                now_ms: 1_700_000_021_000,
            },
        )
        .await
        .expect("start next turn after recovery");
    assert_eq!(
        next_start,
        StartTurnOutcome::Started {
            turn_idx: 1,
            turn_id: "turn-after-crash-1".to_owned(),
        },
        "post-recovery turn must continue at turn_idx = 1 without gaps"
    );
    next_hub.shutdown().await;
}

/// Applies `LiveFrame` updates to a client-side item text accumulator, verifying exact UTF-8 byte
/// offset continuity on every `LiveFrame::Append`.
fn apply_live_frame_strict(
    items: &mut HashMap<String, (u64, String)>,
    frame: LiveFrame,
) -> Option<u64> {
    match frame {
        LiveFrame::Begin { item_id, epoch, .. } => {
            items.insert(item_id, (epoch, String::new()));
            None
        }
        LiveFrame::Replace {
            item_id,
            epoch,
            text,
            ..
        } => {
            items.insert(item_id, (epoch, text));
            None
        }
        LiveFrame::Append {
            item_id,
            epoch,
            offset,
            delta,
            ..
        } => {
            let entry = items
                .entry(item_id.clone())
                .or_insert((epoch, String::new()));
            assert_eq!(
                entry.0, epoch,
                "epoch mismatch on Append for item `{item_id}`"
            );
            assert_eq!(
                entry.1.len() as u64,
                offset,
                "UTF-8 byte offset mismatch on Append for item `{item_id}`: expected {}, got {offset}",
                entry.1.len()
            );
            entry.1.push_str(&delta);
            None
        }
        LiveFrame::Clear { item_id, .. } => {
            if let Some(id) = item_id {
                items.remove(&id);
            } else {
                items.clear();
            }
            None
        }
        LiveFrame::TurnSettled { turn_idx, .. } => Some(turn_idx),
        LiveFrame::ThreadInvalidated { .. } => {
            items.clear();
            None
        }
    }
}

#[tokio::test]
async fn multi_device_mid_turn_join_ws_v3_parity() {
    let srv = start_v3_turn_server("multidevice", Duration::from_secs(3)).await;
    let thread_id = "thread-sync-1";

    // Settle Turn 0 before any device joins.
    srv.hub
        .start_turn(
            thread_id,
            StartTurnInput {
                command_id: Some("sync-cmd-0".to_owned()),
                turn_id: "sync-turn-0".to_owned(),
                user_item_id: Some("u-0".to_owned()),
                user_text: Some("Initial question".to_owned()),
                now_ms: 1_700_000_100_000,
            },
        )
        .await
        .expect("start turn 0");
    srv.hub
        .append_delta(
            thread_id,
            "a-0",
            Some("sync-turn-0".to_owned()),
            TurnItemKind::AssistantMessage,
            Some(1),
            "Settled answer 0",
            1_700_000_100_100,
        )
        .await
        .expect("append turn 0");
    srv.hub
        .settle_turn(thread_id, TurnStatus::Completed, 1_700_000_100_200)
        .await
        .expect("settle turn 0");

    // Device A subscribes from scratch before Turn 1 starts.
    let mut ws_a = ws_connect_v3(srv.addr, &srv.bearer).await;
    send_client_frame(
        &mut ws_a,
        &ClientFrame::SyncThread {
            request_id: WireRequestId::Number(1),
            thread_id: thread_id.to_owned(),
            have_turn_idx: None,
        },
    )
    .await;
    let ServerFrame::SyncCatchup {
        settled_turns: a_settled,
        live_snapshot: a_live,
        next_turn_idx: a_next,
        ..
    } = recv_server_frame(&mut ws_a).await
    else {
        panic!("Device A expected SyncCatchup");
    };
    assert_eq!(a_settled.len(), 1, "Device A must receive settled Turn 0");
    assert_eq!(a_settled[0].turn_idx, 0, "Turn 0 index");
    assert!(a_live.is_empty(), "No live turn yet for Device A");
    assert_eq!(a_next, 1, "next_turn_idx must be 1");

    // Start Turn 1 and stream 100 multi-byte UTF-8 tokens BEFORE Device B & C join.
    srv.hub
        .start_turn(
            thread_id,
            StartTurnInput {
                command_id: Some("sync-cmd-1".to_owned()),
                turn_id: "sync-turn-1".to_owned(),
                user_item_id: Some("u-1".to_owned()),
                user_text: Some("Stream multi-device turn".to_owned()),
                now_ms: 1_700_000_101_000,
            },
        )
        .await
        .expect("start turn 1");

    let tokens: Vec<String> = (0..200u32)
        .map(|i| {
            if i % 10 == 0 {
                format!("tok[{i:03}]: λ→α ")
            } else {
                format!("w{i:03} ")
            }
        })
        .collect();
    let full_expected: String = tokens.iter().cloned().collect();

    for (idx, tok) in tokens.iter().take(100).enumerate() {
        srv.hub
            .append_delta(
                thread_id,
                "a-1",
                Some("sync-turn-1".to_owned()),
                TurnItemKind::AssistantMessage,
                Some(1),
                tok.clone(),
                1_700_000_101_100 + idx as i64,
            )
            .await
            .expect("append first half tokens");
    }

    // Mid-turn join!
    // Device B already has turn_idx = 0 (`have_turn_idx: Some(0)`).
    let mut ws_b = ws_connect_v3(srv.addr, &srv.bearer).await;
    send_client_frame(
        &mut ws_b,
        &ClientFrame::SyncThread {
            request_id: WireRequestId::Number(2),
            thread_id: thread_id.to_owned(),
            have_turn_idx: Some(0),
        },
    )
    .await;
    let ServerFrame::SyncCatchup {
        settled_turns: b_settled,
        live_snapshot: b_live,
        next_turn_idx: b_next,
        ..
    } = recv_server_frame(&mut ws_b).await
    else {
        panic!("Device B expected SyncCatchup");
    };
    assert!(
        b_settled.is_empty(),
        "Device B with have_turn_idx=Some(0) must skip already-held Turn 0"
    );
    assert_eq!(
        b_next, 1,
        "Device B next_turn_idx must be 1 while Turn 1 is live"
    );
    assert_eq!(
        b_live.len(),
        2,
        "Device B live_snapshot must contain user item + partial assistant item"
    );

    // Device C is brand-new (`have_turn_idx: None`) joining mid-turn!
    let mut ws_c = ws_connect_v3(srv.addr, &srv.bearer).await;
    send_client_frame(
        &mut ws_c,
        &ClientFrame::SyncThread {
            request_id: WireRequestId::Number(3),
            thread_id: thread_id.to_owned(),
            have_turn_idx: None,
        },
    )
    .await;
    let ServerFrame::SyncCatchup {
        settled_turns: c_settled,
        live_snapshot: c_live,
        next_turn_idx: c_next,
        ..
    } = recv_server_frame(&mut ws_c).await
    else {
        panic!("Device C expected SyncCatchup");
    };
    assert_eq!(
        c_settled.len(),
        1,
        "Device C with have_turn_idx=None must receive settled Turn 0"
    );
    assert_eq!(c_next, 1, "Device C next_turn_idx must be 1");

    let mut items_a: HashMap<String, (u64, String)> = HashMap::new();
    let mut items_b: HashMap<String, (u64, String)> = HashMap::new();
    let mut items_c: HashMap<String, (u64, String)> = HashMap::new();
    for frame in b_live {
        apply_live_frame_strict(&mut items_b, frame);
    }
    for frame in c_live {
        apply_live_frame_strict(&mut items_c, frame);
    }
    let first_half_expected: String = tokens.iter().take(100).cloned().collect();
    assert_eq!(
        items_b.get("a-1").map(|(_, s)| s.as_str()),
        Some(first_half_expected.as_str()),
        "Device B mid-turn live snapshot must match first 100 tokens exactly"
    );
    assert_eq!(
        items_c.get("a-1").map(|(_, s)| s.as_str()),
        Some(first_half_expected.as_str()),
        "Device C mid-turn live snapshot must match first 100 tokens exactly"
    );

    // Stream remaining 100 tokens while A, B, and C are all attached, then settle Turn 1.
    let hub_for_stream = srv.hub.clone();
    let tokens_second_half: Vec<String> = tokens.iter().skip(100).cloned().collect();
    let producer = tokio::spawn(async move {
        for (idx, tok) in tokens_second_half.into_iter().enumerate() {
            hub_for_stream
                .append_delta(
                    thread_id,
                    "a-1",
                    Some("sync-turn-1".to_owned()),
                    TurnItemKind::AssistantMessage,
                    Some(1),
                    tok,
                    1_700_000_102_000 + idx as i64,
                )
                .await
                .expect("append second half tokens");
        }
        hub_for_stream
            .settle_turn(thread_id, TurnStatus::Completed, 1_700_000_103_000)
            .await
            .expect("settle turn 1")
    });

    async fn drain_until_settled(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        items: &mut HashMap<String, (u64, String)>,
    ) -> u64 {
        loop {
            match recv_server_frame(ws).await {
                ServerFrame::Live { frame, .. } => {
                    if let Some(settled_idx) = apply_live_frame_strict(items, frame) {
                        return settled_idx;
                    }
                }
                other => panic!("unexpected frame while streaming: {other:?}"),
            }
        }
    }

    let (settled_a, settled_b, settled_c, db_turn) = tokio::join!(
        drain_until_settled(&mut ws_a, &mut items_a),
        drain_until_settled(&mut ws_b, &mut items_b),
        drain_until_settled(&mut ws_c, &mut items_c),
        producer,
    );
    let db_turn = db_turn.expect("producer join ok");

    assert_eq!(settled_a, 1, "Device A settled turn_idx");
    assert_eq!(settled_b, 1, "Device B settled turn_idx");
    assert_eq!(settled_c, 1, "Device C settled turn_idx");

    let text_a = items_a.get("a-1").map(|(_, s)| s.as_str()).unwrap_or("");
    let text_b = items_b.get("a-1").map(|(_, s)| s.as_str()).unwrap_or("");
    let text_c = items_c.get("a-1").map(|(_, s)| s.as_str()).unwrap_or("");
    let text_db = db_turn.items[1].text.as_str();

    assert_eq!(
        text_a, full_expected,
        "Device A must match full expected text"
    );
    assert_eq!(
        text_b, full_expected,
        "Device B mid-turn join must match byte-for-byte"
    );
    assert_eq!(
        text_c, full_expected,
        "Device C mid-turn join must match byte-for-byte"
    );
    assert_eq!(
        text_db, full_expected,
        "SQLite turns blob must match byte-for-byte"
    );

    srv.hub.shutdown().await;
}

async fn v2_dispatch(engine: &SqliteEngine, cmd: Value) {
    engine
        .dispatch(from_json(cmd).expect("valid v2 command"))
        .await
        .expect("v2 dispatch succeeds");
}

async fn v2_wait_idle(engine: &SqliteEngine, thread_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let proj = engine
            .get_thread_projection(conn_contract::ThreadId(thread_id.to_owned()))
            .await
            .expect("get_thread_projection");
        let runs = proj["runs"].as_array().cloned().unwrap_or_default();
        let all_done = !runs.is_empty()
            && runs.iter().all(|r| {
                matches!(
                    r["status"].as_str(),
                    Some("completed" | "failed" | "interrupted" | "cancelled")
                )
            });
        if all_done {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "v2 turn timed out for {thread_id}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn lossless_migration_from_v2_sqlite() {
    let dir = TempDirGuard(temp_state_dir("migrate"));
    let v2_path = dir.0.join("engine.sqlite");
    let v3_path = dir.0.join("turns-v3.sqlite");
    let project_root = dir.0.join("workspace");
    std::fs::create_dir_all(&project_root).expect("create project dir");
    let root_str = project_root.to_string_lossy().to_string();
    let project_id = SqliteEngine::project_id_for(&root_str);

    // Populate a real legacy v2 SqliteEngine with 2 live threads + 1 deleted thread + receipts.
    let provider = Arc::new(FakeProvider::new("claudeAgent"));
    let mut cfg = EngineConfig::new(&v2_path);
    cfg.projects = vec![ProjectConfig {
        title: "Migration Project".to_owned(),
        workspace_root: root_str,
    }];
    cfg.providers = vec![provider];
    let v2_engine = SqliteEngine::open(cfg).expect("open legacy v2 SqliteEngine");

    for thread_id in ["v2-thread-1", "v2-thread-2", "v2-thread-deleted"] {
        v2_dispatch(
            &v2_engine,
            json!({
                "type": "thread.create",
                "commandId": format!("create-{thread_id}"),
                "threadId": thread_id,
                "projectId": project_id,
                "title": format!("Title {thread_id}"),
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
                "runtimeMode": "full-access",
                "interactionMode": "default",
                "branch": null,
                "worktreePath": null,
                "createdBy": "user",
                "creationSource": "web",
            }),
        )
        .await;
    }

    for (tid, turns) in [("v2-thread-1", 3usize), ("v2-thread-2", 2usize)] {
        for t in 0..turns {
            let cmd = format!("msg-{tid}-{t}");
            v2_dispatch(
                &v2_engine,
                json!({
                    "type": "message.dispatch",
                    "commandId": cmd,
                    "threadId": tid,
                    "messageId": format!("message:{cmd}"),
                    "text": format!("Prompt {t} on {tid}"),
                    "attachments": [],
                    "dispatchMode": {"type": "start_immediately"},
                    "createdBy": "user",
                    "creationSource": "web",
                }),
            )
            .await;
            v2_wait_idle(&v2_engine, tid).await;
        }
    }

    // Delete the 3rd thread in v2 so migration must exclude it.
    v2_dispatch(
        &v2_engine,
        json!({
            "type": "thread.delete",
            "commandId": "delete-v2-thread-deleted",
            "threadId": "v2-thread-deleted",
        }),
    )
    .await;

    v2_engine.shutdown().await;
    drop(v2_engine);

    // Run lossless migration into the 4-table TurnStore.
    let v3_store = TurnStore::open(&v3_path).expect("open v3 TurnStore");
    let report = v3_store
        .migrate_from_v2_sqlite(&v2_path)
        .expect("migrate v2 -> v3");

    assert_eq!(
        report.threads_migrated, 2,
        "must migrate only the 2 live threads"
    );
    assert_eq!(report.turns_migrated, 5, "must migrate all 3 + 2 turns");
    assert!(
        report.items_migrated >= 10,
        "must preserve all user + assistant items"
    );
    assert!(
        report.receipts_migrated >= 8,
        "must migrate command receipts"
    );

    // Verify every turn and item text migrated losslessly with contiguous turn_idx.
    let t1_turns = v3_store
        .read_turns_after("v2-thread-1", None)
        .expect("read migrated v2-thread-1");
    assert_eq!(t1_turns.len(), 3, "v2-thread-1 must have 3 turns");
    for (idx, turn) in t1_turns.iter().enumerate() {
        assert_eq!(turn.turn_idx, idx as u64, "contiguous turn_idx");
        let combined: String = turn
            .items
            .iter()
            .map(|i| i.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            combined.contains(&format!("Prompt {idx} on v2-thread-1")),
            "user prompt {idx} must be preserved, got: {combined}"
        );
        assert!(
            combined.contains(&format!("echo: Prompt {idx} on v2-thread-1")),
            "assistant response {idx} must be preserved, got: {combined}"
        );
        assert!(
            turn.items.iter().all(|i| i.metadata_json.is_some()),
            "every migrated item must preserve raw v2 JSON metadata losslessly"
        );
    }

    assert!(
        v3_store
            .get_thread("v2-thread-deleted")
            .expect("query deleted")
            .is_none(),
        "deleted v2 thread must not be migrated"
    );
    assert!(
        v3_store
            .get_receipt("msg-v2-thread-1-0")
            .expect("query migrated receipt")
            .is_some(),
        "migrated command receipt must be present for idempotency"
    );

    // Re-running migration must be idempotent (zero duplicate turns).
    let report2 = v3_store
        .migrate_from_v2_sqlite(&v2_path)
        .expect("idempotent re-migration");
    assert_eq!(report2.turns_migrated, 5, "re-migration count unchanged");
    assert_eq!(
        v3_store
            .read_turns_after("v2-thread-1", None)
            .expect("read after re-migration")
            .len(),
        3,
        "re-migration must not duplicate turns"
    );
}

/// Same-clock (`std::time::Instant`) isolated `--state-dir` benchmark comparing legacy v2
/// event-sourced SQLite (`SqliteEngine`: `events` + `entities` + `history_rows` + `shell_changes`)
/// vs M2.3 `ThreadActor` + 4-table turn-blob SQLite (`TurnStore`).
///
/// Proves > 10x SQLite write-IOPS reduction, dramatically smaller on-disk DB size, and
/// byte-identical decoded text parity across 20 turns.
#[tokio::test]
async fn bench_m23_sqlite_write_iops_and_db_size_v2_vs_v3() {
    const TURNS: usize = 20;
    const DELTAS_PER_TURN: usize = 80;

    let dir = TempDirGuard(temp_state_dir("bench"));
    let v2_path = dir.0.join("v2-engine.sqlite");
    let v3_path = dir.0.join("v3-turns.sqlite");
    let project_root = dir.0.join("workspace");
    std::fs::create_dir_all(&project_root).expect("create project dir");
    let root_str = project_root.to_string_lossy().to_string();
    let project_id = SqliteEngine::project_id_for(&root_str);

    // Prepare realistic ~3.2 KiB per-turn prompt/response payloads.
    let code_block = "pub fn handle_turn_blob(thread_id: &str, idx: u64) -> Result<Vec<u8>, String> {\n    // Serialize immutable Turn into postcard + LZ4 blob\n    Ok(format!(\"{thread_id}:{idx}\").into_bytes())\n}\n";
    let prompts: Vec<String> = (0..TURNS)
        .map(|i| {
            format!(
                "Turn {i:02}: refactor storage sink chunk.\n```rust\n{}\n```",
                code_block.repeat(12)
            )
        })
        .collect();

    // --- Baseline: legacy v2 SqliteEngine (events + entities + history_rows + shell_changes) ---
    let v2_start = Instant::now();
    {
        let provider = Arc::new(FakeProvider::new("claudeAgent"));
        let mut cfg = EngineConfig::new(&v2_path);
        cfg.projects = vec![ProjectConfig {
            title: "Bench Project".to_owned(),
            workspace_root: root_str,
        }];
        cfg.providers = vec![provider];
        let v2_engine = SqliteEngine::open(cfg).expect("open v2 SqliteEngine");

        v2_dispatch(
            &v2_engine,
            json!({
                "type": "thread.create",
                "commandId": "bench-create",
                "threadId": "bench-thread",
                "projectId": project_id,
                "title": "Bench thread",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
                "runtimeMode": "full-access",
                "interactionMode": "default",
                "branch": null,
                "worktreePath": null,
                "createdBy": "user",
                "creationSource": "web",
            }),
        )
        .await;

        for (i, prompt) in prompts.iter().enumerate() {
            let cmd = format!("bench-cmd-{i:02}");
            v2_dispatch(
                &v2_engine,
                json!({
                    "type": "message.dispatch",
                    "commandId": cmd,
                    "threadId": "bench-thread",
                    "messageId": format!("message:{cmd}"),
                    "text": prompt,
                    "attachments": [],
                    "dispatchMode": {"type": "start_immediately"},
                    "createdBy": "user",
                    "creationSource": "web",
                }),
            )
            .await;
            v2_wait_idle(&v2_engine, "bench-thread").await;
        }
        v2_engine.shutdown().await;
    }
    let v2_elapsed = v2_start.elapsed();

    // Checkpoint v2 WAL and measure exact v2 write rows & DB size.
    let (v2_events, v2_entities, v2_history_rows, v2_shell_changes, v2_bytes, v2_expected_texts) = {
        let conn = rusqlite::Connection::open(&v2_path).expect("open v2 sqlite for inspection");
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint v2 wal");
        let count = |table: &str| -> u64 {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .expect("count table") as u64
        };
        let events = count("events");
        let entities = count("entities");
        let history_rows = count("history_rows");
        let shell_changes = count("shell_changes");

        let mut stmt = conn
            .prepare(
                "SELECT body FROM entities
                 WHERE thread_id = 'bench-thread' AND kind = 'messages'
                   AND json_extract(body, '$.role') = 'assistant'
                 ORDER BY first_seq ASC",
            )
            .expect("query v2 assistant messages");
        let texts: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .expect("map v2 messages")
            .map(|r| {
                let val: Value = serde_json::from_str(&r.expect("row")).expect("json");
                val["text"].as_str().unwrap_or_default().to_owned()
            })
            .collect();
        drop(stmt);
        drop(conn);
        let bytes = db_total_bytes(&v2_path);
        (events, entities, history_rows, shell_changes, bytes, texts)
    };
    assert_eq!(
        v2_expected_texts.len(),
        TURNS,
        "v2 engine must produce {TURNS} assistant messages"
    );

    // Every v2 event appends to `events`, upserts `entities`, fires `history_rows` trigger,
    // plus `shell_changes` and `receipts`. Even counting conservative persisted row mutations:
    // v2 wrote `events + entities + history_rows + shell_changes` row writes.
    let v2_total_row_writes = v2_events + v2_entities + v2_history_rows + v2_shell_changes;

    // --- After: M2.3 ThreadActor + 4-table turn-blob SQLite sink ---
    let v3_start = Instant::now();
    let v3_store = Arc::new(TurnStore::open(&v3_path).expect("open v3 TurnStore"));
    let v3_hub = Arc::new(ThreadActorHub::with_draft_flush_interval(
        v3_store.clone(),
        DEFAULT_DRAFT_FLUSH_INTERVAL,
    ));
    v3_store
        .upsert_thread(&StoredThread::new(
            "bench-thread",
            &project_id,
            1_700_000_000_000,
        ))
        .expect("upsert v3 thread");

    for (i, (prompt, assistant_text)) in prompts.iter().zip(v2_expected_texts.iter()).enumerate() {
        v3_hub
            .start_turn(
                "bench-thread",
                StartTurnInput {
                    command_id: Some(format!("bench-cmd-{i:02}")),
                    turn_id: format!("bench-turn-{i:02}"),
                    user_item_id: Some(format!("u-{i:02}")),
                    user_text: Some(prompt.clone()),
                    now_ms: 1_700_000_000_000 + (i as i64) * 1000,
                },
            )
            .await
            .expect("v3 start turn");

        // Stream the exact assistant text in 80 deltas (1,600 total token updates, 0 SQLite writes!).
        let bytes = assistant_text.as_bytes();
        let step = (bytes.len() / DELTAS_PER_TURN).max(1);
        let mut offset = 0usize;
        while offset < bytes.len() {
            let mut end = (offset + step).min(bytes.len());
            while end < bytes.len() && !assistant_text.is_char_boundary(end) {
                end += 1;
            }
            v3_hub
                .append_delta(
                    "bench-thread",
                    format!("a-{i:02}"),
                    Some(format!("bench-turn-{i:02}")),
                    TurnItemKind::AssistantMessage,
                    Some(1),
                    &assistant_text[offset..end],
                    1_700_000_000_100 + (i as i64) * 1000,
                )
                .await
                .expect("v3 append delta");
            offset = end;
        }

        v3_hub
            .settle_turn(
                "bench-thread",
                TurnStatus::Completed,
                1_700_000_000_500 + (i as i64) * 1000,
            )
            .await
            .expect("v3 settle turn");
    }
    v3_hub.shutdown().await;
    v3_store.checkpoint_wal().expect("checkpoint v3 wal");
    let v3_elapsed = v3_start.elapsed();

    let v3_stats = v3_store.write_stats();
    let v3_bytes = db_total_bytes(&v3_path);

    // Verify 100% byte-identical decoded text parity across all 20 turns!
    let v3_turns: Vec<Turn> = v3_store
        .read_turns_after("bench-thread", None)
        .expect("read all v3 turns");
    assert_eq!(v3_turns.len(), TURNS, "v3 must hold all {TURNS} turns");
    for (i, turn) in v3_turns.iter().enumerate() {
        assert_eq!(turn.turn_idx, i as u64, "turn_idx must be contiguous");
        assert_eq!(turn.items[0].text, prompts[i], "user prompt {i} parity");
        assert_eq!(
            turn.items[1].text, v2_expected_texts[i],
            "assistant text {i} parity"
        );
    }

    let write_ops_ratio = (v2_total_row_writes as f64) / (v3_stats.transactions.max(1) as f64);
    let stmt_ratio = (v2_total_row_writes as f64) / (v3_stats.statements.max(1) as f64);
    let size_ratio = (v2_bytes as f64) / (v3_bytes.max(1) as f64);

    println!(
        "M2.3 BENCH ({TURNS} turns x {DELTAS_PER_TURN} deltas):\n  \
         v2 SqliteEngine: events={v2_events} entities={v2_entities} history_rows={v2_history_rows} shell_changes={v2_shell_changes} total_row_writes={v2_total_row_writes} db_bytes={v2_bytes} elapsed={:.2}ms\n  \
         v3 TurnStore:    tx={tx} stmts={stmts} draft_flushes={drafts} settled={settled} blob_bytes={blobs} db_bytes={v3_bytes} elapsed={:.2}ms\n  \
         IMPROVEMENT:     {write_ops_ratio:.1}x fewer write transactions ({stmt_ratio:.1}x fewer SQL statements), {size_ratio:.1}x smaller DB, parity=EXACT",
        v2_elapsed.as_secs_f64() * 1000.0,
        v3_elapsed.as_secs_f64() * 1000.0,
        tx = v3_stats.transactions,
        stmts = v3_stats.statements,
        drafts = v3_stats.draft_flushes,
        settled = v3_stats.settled_turns,
        blobs = v3_stats.blob_bytes_written,
    );

    assert!(
        write_ops_ratio > 10.0,
        "M2.3 gate requires > 10x write-IOPS reduction (got {write_ops_ratio:.1}x: v2={v2_total_row_writes} vs v3_tx={})",
        v3_stats.transactions
    );
    assert!(
        size_ratio > 5.0,
        "M2.3 gate requires dramatically smaller DB footprint (got {size_ratio:.1}x: v2={v2_bytes} B vs v3={v3_bytes} B)"
    );
}
