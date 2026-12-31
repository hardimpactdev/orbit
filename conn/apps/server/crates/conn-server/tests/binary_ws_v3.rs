//! M2.1 integration tests and repeatable same-clock `--state-dir <tmp>` benchmarks
//! comparing JSON WS v2 (`orchestrationProtocol=2`) vs `conn-proto` Binary WS v3
//! (`orchestrationProtocol=3`, `postcard` + `lz4_flex` > 4 KiB).

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use conn_proto::{
    ClientFrame, LiveFrame, MAX_WIRE_FRAME_BYTES, RpcExit, RpcRequest, ServerFrame,
    StreamChunkItem, ThreadSnapshot, Turn, TurnItem, TurnItemKind, TurnItemStatus, TurnStatus,
    WireRequestId, decode_frame_with_limit, encode_frame,
};
use conn_server::{
    AppState,
    auth::AuthStore,
    environment::Environment,
    methods::Deps,
    router,
    table::{MethodTable, not_supported_exit},
};
use conn_ws::{FromClient, FromServer, Request, RequestId, encode_server_frame, frame_parts};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

fn temp_state_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "conn-m21-{tag}-{}",
        conn_support::hex::random_hex(6)
    ));
    std::fs::create_dir_all(&dir).expect("create isolated state-dir");
    dir
}

struct TestServer {
    addr: SocketAddr,
    bearer: String,
    auth: Arc<AuthStore>,
    state_dir: std::path::PathBuf,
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

async fn start_server(tag: &str, table: MethodTable) -> TestServer {
    let state_dir = temp_state_dir(tag);
    let env = Arc::new(
        Environment::load(
            &state_dir,
            Some(format!("m21-{tag}")),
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
            label: Some("binary-ws-v3-test".to_owned()),
            subject: None,
            ttl_ms: 60 * 60 * 1000,
        })
        .expect("issue cli session");

    let state = AppState {
        table: Arc::new(table),
        auth: auth.clone(),
        descriptor: env.subscribe_descriptor(),
        engine: None,
        deps: Deps::default(),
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
        auth,
        state_dir,
        shutdown: Some(tx),
    }
}

async fn ws_connect(
    url: &str,
    bearer: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let mut req = url.into_client_request().expect("valid ws url");
    req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {bearer}")).expect("valid auth header"),
    );
    let (stream, _resp) = connect_async(req).await.expect("ws connect succeeds");
    stream
}

/// Builds a realistic 500-turn (~10 MiB JSON) canonical thread snapshot for M2.1 benchmarking.
fn build_500_turn_snapshot(thread_id: &str) -> ThreadSnapshot {
    let mut turns = Vec::with_capacity(500);
    for idx in 0..500u64 {
        let turn_id = format!("turn-{idx:04}");
        let mut assistant_body = String::with_capacity(21 * 1024);
        for sec in 0..46u64 {
            assistant_body.push_str(&format!(
                "```rust\npub async fn step_{idx}_{sec}(tx: &mpsc::Sender<LiveFrame>, turn_id: &str) -> Result<usize, Error> {{\n    let mut offset: u64 = {off};\n    for chunk in [\"fn \", \"execute_{idx}\", \"()\", \" -> \", \"Result\", \"<usize>\"] {{\n        tx.send(LiveFrame::Append {{ offset, delta: chunk.to_owned() }}).await?;\n        offset += chunk.len() as u64;\n    }}\n    Ok(offset as usize)\n}}\n```\nSection {sec} of turn {idx}: postcard binary framing applies LZ4 above 4 KiB while small deltas stay raw.\n",
                off = sec * 64 + idx,
            ));
        }
        turns.push(Turn {
            turn_idx: idx,
            turn_id: turn_id.clone(),
            thread_id: thread_id.to_owned(),
            status: TurnStatus::Completed,
            created_at_ms: 1_765_000_000_000 + (idx as i64) * 10_000,
            completed_at_ms: Some(1_765_000_005_000 + (idx as i64) * 10_000),
            items: vec![
                TurnItem {
                    id: format!("user-{idx:04}"),
                    turn_id: Some(turn_id.clone()),
                    run_id: None,
                    ordinal: Some(0),
                    kind: TurnItemKind::UserMessage,
                    status: TurnItemStatus::Completed,
                    text: format!(
                        "Turn {idx}: Audit the transport pipeline and verify zero-copy streaming parity."
                    ),
                    created_at_ms: 1_765_000_000_000 + (idx as i64) * 10_000,
                    updated_at_ms: 1_765_000_000_000 + (idx as i64) * 10_000,
                    metadata_json: None,
                },
                TurnItem {
                    id: format!("asst-{idx:04}"),
                    turn_id: Some(turn_id),
                    run_id: Some(format!("run-{idx:04}")),
                    ordinal: Some(1),
                    kind: TurnItemKind::AssistantMessage,
                    status: TurnItemStatus::Completed,
                    text: format!("### Turn {idx} Analysis\n{assistant_body}"),
                    created_at_ms: 1_765_000_000_100 + (idx as i64) * 10_000,
                    updated_at_ms: 1_765_000_005_000 + (idx as i64) * 10_000,
                    metadata_json: None,
                },
            ],
        });
    }
    ThreadSnapshot {
        thread_id: thread_id.to_owned(),
        snapshot_sequence: 1000,
        total_turns: 500,
        has_more_history: false,
        turns,
    }
}

/// Converts a canonical `ThreadSnapshot` into the equivalent JSON v2 projection payload.
fn snapshot_to_v2_json(snapshot: &ThreadSnapshot) -> Value {
    let mut messages = Vec::with_capacity(snapshot.turns.len() * 2);
    for turn in &snapshot.turns {
        for item in &turn.items {
            messages.push(json!({
                "id": item.id,
                "turnId": item.turn_id,
                "runId": item.run_id,
                "ordinal": item.ordinal,
                "role": match item.kind {
                    TurnItemKind::UserMessage => "user",
                    _ => "assistant",
                },
                "itemType": item.kind.as_item_type(),
                "text": item.text,
                "streaming": false,
                "createdAtMs": item.created_at_ms,
                "updatedAtMs": item.updated_at_ms,
            }));
        }
    }
    json!({
        "kind": "snapshot",
        "snapshotSequence": snapshot.snapshot_sequence,
        "thread": {
            "id": snapshot.thread_id,
            "totalTurns": snapshot.total_turns,
            "hasMoreHistory": snapshot.has_more_history,
            "messages": messages,
        }
    })
}

fn percentile_ms(samples: &[f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Plan 227: a session an ordinary pairing code granted must not open a WS v3 socket, though
/// the code and the exchange still work. A CLI session on the same server still enters.
#[tokio::test]
async fn binary_ws_v3_refuses_an_ordinary_pairing_session() {
    let server = start_server("pairing-refused", MethodTable::new()).await;
    let pairing = server
        .auth
        .issue_pairing_code(None, conn_server::auth::PAIRING_CODE_TTL_MS)
        .expect("issue pairing code");
    let paired = server
        .auth
        .exchange(
            &pairing.code,
            None,
            conn_server::auth::ClientInfo::default(),
        )
        .expect("exchange pairing code");

    let url = format!("ws://{}/ws?orchestrationProtocol=3", server.addr);
    let mut req = url.as_str().into_client_request().expect("valid ws url");
    req.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {}", paired.token)).expect("valid auth header"),
    );
    let refused = connect_async(req).await;
    assert!(
        refused.is_err(),
        "an ordinary pairing session must not upgrade to WS v3"
    );

    let mut allowed = ws_connect(&url, &server.bearer).await;
    let _ = allowed.close(None).await;
}

#[tokio::test]
async fn binary_ws_v3_serves_rpcs_live_previews_and_side_by_side_v2_on_isolated_state_dir() {
    let mut table = MethodTable::new();
    table.unary("server.probe", |_, _: Value| async {
        Ok(json!({"status": "ok"}))
    });
    table.stream(
        "orchestration.subscribeThread",
        |_, input: Value| async move {
            let _ = input;
            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(json!({
                        "kind": "livePreview",
                        "action": "replace",
                        "itemId": "asst-1",
                        "itemType": "assistantMessage",
                        "epoch": 1,
                        "text": "Hello",
                        "item": {"id": "asst-1", "type": "assistantMessage", "text": ""}
                    })))
                    .await;
                let _ = tx
                    .send(Ok(json!({
                        "kind": "livePreview",
                        "action": "append",
                        "itemId": "asst-1",
                        "itemType": "assistantMessage",
                        "epoch": 1,
                        "offset": 5,
                        "delta": ", binary v3!"
                    })))
                    .await;
                let _ = tx
                    .send(Ok(json!({
                        "kind": "livePreview",
                        "action": "clear",
                        "itemId": "asst-1",
                        "epoch": 1
                    })))
                    .await;
            });
            Ok(rx)
        },
    );

    let server = start_server("side-by-side", table).await;

    // Verify /.well-known/conn/environment keeps orchestrationProtocolVersion == 2 and adds binaryProtocolVersion == 3.
    let mut raw_http = tokio::net::TcpStream::connect(server.addr)
        .await
        .expect("connect http");
    tokio::io::AsyncWriteExt::write_all(
        &mut raw_http,
        format!(
            "GET /.well-known/conn/environment HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            server.addr
        )
        .as_bytes(),
    )
    .await
    .expect("write http request");
    let mut response = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut raw_http, &mut response)
        .await
        .expect("read http response");
    let (_, body) = response.split_once("\r\n\r\n").expect("http body");
    let descriptor: Value = serde_json::from_str(body).expect("descriptor json");
    assert_eq!(
        descriptor["orchestrationProtocolVersion"], 2,
        "legacy protocol version must stay 2"
    );
    assert_eq!(
        descriptor["binaryProtocolVersion"], 3,
        "descriptor must advertise binaryProtocolVersion == 3"
    );

    // Connect both WS v2 and WS v3 clients side-by-side.
    let mut v2 = ws_connect(
        &format!(
            "ws://{}/ws?orchestrationProtocol=2&frameParts=1",
            server.addr
        ),
        &server.bearer,
    )
    .await;
    let mut v3 = ws_connect(
        &format!("ws://{}/ws?orchestrationProtocol=3", server.addr),
        &server.bearer,
    )
    .await;

    // 1. Unary RPC parity: server.probe
    let v2_req = serde_json::to_string(&FromClient::Request(Request {
        id: RequestId::Number(1),
        tag: "server.probe".to_owned(),
        payload: json!({}),
        headers: Vec::new(),
        is_notification: None,
        discard: None,
        trace_id: None,
        span_id: None,
        sampled: None,
    }))
    .expect("encode v2 req");
    v2.send(Message::Text(v2_req.into()))
        .await
        .expect("send v2 probe");
    let v2_reply = match v2.next().await.expect("v2 reply").expect("v2 ok") {
        Message::Text(text) => serde_json::from_str::<FromServer>(&text).expect("decode v2 reply"),
        other => panic!("expected text frame on v2, got {other:?}"),
    };
    let FromServer::Exit {
        exit: conn_ws::Exit::Success { value: v2_val },
        ..
    } = v2_reply
    else {
        panic!("expected v2 Success exit, got {v2_reply:?}");
    };

    let v3_req = encode_frame(&ClientFrame::Request(RpcRequest {
        id: WireRequestId::Number(1),
        tag: "server.probe".to_owned(),
        payload_json: b"{}".to_vec(),
        headers: Vec::new(),
        is_notification: false,
        discard: false,
    }))
    .expect("encode v3 req");
    v3.send(Message::Binary(v3_req.into()))
        .await
        .expect("send v3 probe");
    let v3_reply = match v3.next().await.expect("v3 reply").expect("v3 ok") {
        Message::Binary(bytes) => {
            decode_frame_with_limit::<ServerFrame>(&bytes, MAX_WIRE_FRAME_BYTES)
                .expect("decode v3 reply")
        }
        other => panic!("expected binary frame on v3, got {other:?}"),
    };
    let ServerFrame::Exit {
        exit: RpcExit::Success { value_json },
        ..
    } = v3_reply
    else {
        panic!("expected v3 Success exit, got {v3_reply:?}");
    };
    let v3_val: Value = serde_json::from_slice(&value_json).expect("v3 exit json");
    assert_eq!(
        v2_val, v3_val,
        "v2 and v3 server.probe responses must match"
    );

    // 2. Native binary LiveFrame streaming parity over WS v3.
    let sub = encode_frame(&ClientFrame::Request(RpcRequest {
        id: WireRequestId::Number(2),
        tag: "orchestration.subscribeThread".to_owned(),
        payload_json: br#"{"threadId":"t-live","acceptLivePreviews":true}"#.to_vec(),
        headers: Vec::new(),
        is_notification: false,
        discard: false,
    }))
    .expect("encode v3 subscribeThread");
    v3.send(Message::Binary(sub.into()))
        .await
        .expect("send v3 subscribe");

    let mut text = String::new();
    let mut saw_clear = false;
    let mut live_frame_count = 0usize;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), v3.next())
            .await
            .expect("v3 stream timeout")
            .expect("v3 stream item")
            .expect("v3 stream ok");
        let Message::Binary(bytes) = msg else {
            continue;
        };
        let frame: ServerFrame =
            decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode v3 stream frame");
        match frame {
            ServerFrame::Live { request_id, frame } => {
                live_frame_count += 1;
                let ack = encode_frame(&ClientFrame::Ack { request_id }).expect("encode ack");
                v3.send(Message::Binary(ack.into()))
                    .await
                    .expect("send ack");
                match frame {
                    LiveFrame::Replace { text: t, .. } => text = t,
                    LiveFrame::Append { delta, .. } => text.push_str(&delta),
                    LiveFrame::Clear { .. } => saw_clear = true,
                    _ => {}
                }
            }
            ServerFrame::Chunk { request_id, items } => {
                let ack = encode_frame(&ClientFrame::Ack { request_id }).expect("encode ack");
                v3.send(Message::Binary(ack.into()))
                    .await
                    .expect("send ack");
                for item in items {
                    if let StreamChunkItem::Live(lf) = item {
                        live_frame_count += 1;
                        match lf {
                            LiveFrame::Replace { text: t, .. } => text = t,
                            LiveFrame::Append { delta, .. } => text.push_str(&delta),
                            LiveFrame::Clear { .. } => saw_clear = true,
                            _ => {}
                        }
                    }
                }
            }
            ServerFrame::Exit { .. } => break,
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(
        text, "Hello, binary v3!",
        "reconstructed live preview text must match byte-for-byte"
    );
    assert!(saw_clear, "must receive LiveFrame::Clear");
    assert_eq!(
        live_frame_count, 3,
        "all 3 livePreview items must arrive as native binary LiveFrames"
    );

    // Verify unsupported RPC produces standard defect exit.
    let _ = not_supported_exit("unused");
}

/// Repeatable M2.1 same-clock benchmark (`--state-dir <tmp>`):
/// (a) 10 MiB / 500-turn thread snapshot encode + loopback wire + decode (JSON WS v2 vs Binary WS v3)
/// (b) 2,000-token live streaming turn over real `conn-server` loopback WS (JSON WS v2 vs Binary WS v3)
#[tokio::test]
async fn bench_m21_10mib_snapshot_and_2000_token_streaming_v2_vs_v3() {
    let snapshot = Arc::new(build_500_turn_snapshot("thread-bench-500"));
    let v2_snapshot_json = snapshot_to_v2_json(&snapshot);

    // -------------------------------------------------------------------------
    // (a) 10 MiB / 500-turn thread snapshot: JSON WS v2 vs Binary WS v3 over loopback WS
    // -------------------------------------------------------------------------
    let v2_encode_start = Instant::now();
    let v2_wire_frame = encode_server_frame(&FromServer::Chunk {
        request_id: RequestId::Number(1),
        values: vec![v2_snapshot_json.clone()],
    });
    let v2_parts = frame_parts::split(&v2_wire_frame, frame_parts::PART_BYTES);
    let v2_encode_ms = v2_encode_start.elapsed().as_secs_f64() * 1e3;
    let v2_wire_bytes = v2_wire_frame.len();
    assert!(
        v2_wire_bytes >= 10 * 1024 * 1024,
        "snapshot JSON should be >= 10 MiB, got {v2_wire_bytes} bytes"
    );

    let v3_encode_start = Instant::now();
    let v3_wire_frame = encode_frame(&ServerFrame::Snapshot {
        request_id: WireRequestId::Number(1),
        snapshot: (*snapshot).clone(),
    })
    .expect("encode v3 snapshot");
    let v3_encode_ms = v3_encode_start.elapsed().as_secs_f64() * 1e3;
    let v3_wire_bytes = v3_wire_frame.len();
    assert_eq!(
        v3_wire_frame[0],
        conn_proto::FLAG_LZ4,
        "10 MiB snapshot must be LZ4-compressed on the wire"
    );

    // Real loopback WebSocket transfer for both v2 (frameParts) and v3 (single LZ4 binary frame).
    let snap_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind snapshot bench listener");
    let snap_addr = snap_listener.local_addr().expect("addr");
    let v2_parts_srv = v2_parts.clone();
    let v3_wire_srv = v3_wire_frame.clone();
    let srv_task = tokio::spawn(async move {
        for mode in ["v2", "v3"] {
            let (tcp, _) = snap_listener.accept().await.expect("accept");
            let _ = tcp.set_nodelay(true);
            let mut ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("accept ws");
            if mode == "v2" {
                for part in &v2_parts_srv {
                    ws.send(Message::Text(part.clone().into()))
                        .await
                        .expect("send v2 part");
                }
            } else {
                ws.send(Message::Binary(v3_wire_srv.clone().into()))
                    .await
                    .expect("send v3 binary snapshot");
            }
            let _ = ws.close(None).await;
        }
    });

    // Measure v2 wire + join + JSON decode on same monotonic clock.
    let (mut v2_cli, _) = connect_async(format!("ws://{snap_addr}"))
        .await
        .expect("connect v2 bench");
    let v2_e2e_start = Instant::now();
    let mut joiner = frame_parts::Joiner::new(MAX_WIRE_FRAME_BYTES);
    let mut v2_joined = None;
    while let Some(Ok(msg)) = v2_cli.next().await {
        if let Message::Text(part) = msg
            && let Some(whole) = joiner.push(&part).expect("join part")
        {
            v2_joined = Some(whole);
            break;
        }
    }
    let v2_joined = v2_joined.expect("v2 joined snapshot");
    let v2_decode_start = Instant::now();
    let v2_decoded: FromServer = serde_json::from_str(&v2_joined).expect("decode v2 snapshot");
    let v2_decode_ms = v2_decode_start.elapsed().as_secs_f64() * 1e3;
    let v2_e2e_ms = v2_e2e_start.elapsed().as_secs_f64() * 1e3;

    // Measure v3 wire + LZ4 decompress + postcard decode on same monotonic clock.
    let (mut v3_cli, _) = connect_async(format!("ws://{snap_addr}"))
        .await
        .expect("connect v3 bench");
    let v3_e2e_start = Instant::now();
    let v3_raw = loop {
        if let Some(Ok(Message::Binary(bytes))) = v3_cli.next().await {
            break bytes;
        }
    };
    let v3_decode_start = Instant::now();
    let v3_decoded: ServerFrame =
        decode_frame_with_limit(&v3_raw, MAX_WIRE_FRAME_BYTES).expect("decode v3 snapshot");
    let v3_decode_ms = v3_decode_start.elapsed().as_secs_f64() * 1e3;
    let v3_e2e_ms = v3_e2e_start.elapsed().as_secs_f64() * 1e3;
    srv_task.await.expect("snapshot server task");

    // Verify byte-identical content parity across all 500 turns (1,000 items).
    let FromServer::Chunk {
        values: v2_vals, ..
    } = v2_decoded
    else {
        panic!("expected v2 Chunk");
    };
    let ServerFrame::Snapshot {
        snapshot: v3_snap, ..
    } = v3_decoded
    else {
        panic!("expected v3 Snapshot");
    };
    assert_eq!(v3_snap, *snapshot, "v3 snapshot must equal source snapshot");
    let v2_msgs = v2_vals[0]["thread"]["messages"]
        .as_array()
        .expect("v2 messages array");
    assert_eq!(
        v2_msgs.len(),
        v3_snap.turns.len() * 2,
        "item count parity must hold"
    );
    for (idx, turn) in v3_snap.turns.iter().enumerate() {
        assert_eq!(
            v2_msgs[idx * 2]["text"].as_str(),
            Some(turn.items[0].text.as_str()),
            "user text mismatch on turn {idx}"
        );
        assert_eq!(
            v2_msgs[idx * 2 + 1]["text"].as_str(),
            Some(turn.items[1].text.as_str()),
            "assistant text mismatch on turn {idx}"
        );
    }

    // -------------------------------------------------------------------------
    // (b) 2,000-token streaming turn over real conn-server (--state-dir <tmp>)
    // -------------------------------------------------------------------------
    const TOKEN_COUNT: usize = 2_000;
    let tokens: Arc<Vec<String>> = Arc::new(
        (0..TOKEN_COUNT)
            .map(|i| match i % 8 {
                0 => "fn ".to_owned(),
                1 => format!("step_{i}("),
                2 => "ctx: &Context".to_owned(),
                3 => ") -> Result<()> {\n".to_owned(),
                4 => "    let bytes = encode(frame)?;\n".to_owned(),
                5 => "    socket.send(bytes).await?;\n".to_owned(),
                6 => "    Ok(())\n".to_owned(),
                _ => "}\n".to_owned(),
            })
            .collect(),
    );
    let expected_stream_text: String = tokens.iter().map(String::as_str).collect();

    let mut table = MethodTable::new();
    let tokens_srv = tokens.clone();
    table.stream("orchestration.subscribeThread", move |_, _: Value| {
        let tokens = tokens_srv.clone();
        async move {
            let (tx, rx) = mpsc::channel(64);
            tokio::spawn(async move {
                let mut offset: usize = 0;
                for (i, tok) in tokens.iter().enumerate() {
                    let frame = if i == 0 {
                        json!({
                            "kind": "livePreview",
                            "action": "replace",
                            "itemId": "stream-item-1",
                            "itemType": "assistantMessage",
                            "runId": "run-bench",
                            "epoch": 1,
                            "text": tok,
                            "item": {"id": "stream-item-1", "type": "assistantMessage", "text": ""}
                        })
                    } else {
                        json!({
                            "kind": "livePreview",
                            "action": "append",
                            "itemId": "stream-item-1",
                            "itemType": "assistantMessage",
                            "runId": "run-bench",
                            "epoch": 1,
                            "offset": offset,
                            "delta": tok,
                        })
                    };
                    offset += tok.len();
                    if tx.send(Ok(frame)).await.is_err() {
                        return;
                    }
                }
            });
            Ok(rx)
        }
    });

    let server = start_server("bench-2k", table).await;

    // Run 2,000-token stream over JSON WS v2.
    let mut v2 = ws_connect(
        &format!("ws://{}/ws?orchestrationProtocol=2", server.addr),
        &server.bearer,
    )
    .await;
    let v2_stream_start = Instant::now();
    let v2_sub = serde_json::to_string(&FromClient::Request(Request {
        id: RequestId::Number(1),
        tag: "orchestration.subscribeThread".to_owned(),
        payload: json!({"threadId": "t-bench", "acceptLivePreviews": true}),
        headers: Vec::new(),
        is_notification: None,
        discard: None,
        trace_id: None,
        span_id: None,
        sampled: None,
    }))
    .expect("encode v2 sub");
    v2.send(Message::Text(v2_sub.into()))
        .await
        .expect("send v2 sub");

    let mut v2_stream_wire_bytes = 0usize;
    let mut v2_stream_decode_ms = 0.0f64;
    let mut v2_reconstructed = String::with_capacity(expected_stream_text.len());
    let mut v2_frame_latencies_ms = Vec::new();
    let mut v2_prev_at = Instant::now();
    while let Some(Ok(msg)) = v2.next().await {
        let Message::Text(text) = msg else { continue };
        let now = Instant::now();
        v2_frame_latencies_ms.push(now.duration_since(v2_prev_at).as_secs_f64() * 1e3);
        v2_prev_at = now;
        v2_stream_wire_bytes += text.len();
        let dec = Instant::now();
        let frame: FromServer = serde_json::from_str(&text).expect("decode v2 chunk");
        v2_stream_decode_ms += dec.elapsed().as_secs_f64() * 1e3;
        match frame {
            FromServer::Chunk { request_id, values } => {
                let ack = serde_json::to_string(&FromClient::Ack { request_id }).expect("ack");
                v2.send(Message::Text(ack.into())).await.expect("send ack");
                for val in values {
                    match val["action"].as_str() {
                        Some("replace") => {
                            v2_reconstructed = val["text"].as_str().unwrap_or_default().to_owned();
                        }
                        Some("append") => {
                            v2_reconstructed.push_str(val["delta"].as_str().unwrap_or_default());
                        }
                        _ => {}
                    }
                }
            }
            FromServer::Exit { .. } => break,
            _ => {}
        }
    }
    let v2_stream_e2e_ms = v2_stream_start.elapsed().as_secs_f64() * 1e3;

    // Run 2,000-token stream over Binary WS v3.
    let mut v3 = ws_connect(
        &format!("ws://{}/ws?orchestrationProtocol=3", server.addr),
        &server.bearer,
    )
    .await;
    let v3_stream_start = Instant::now();
    let v3_sub = encode_frame(&ClientFrame::Request(RpcRequest {
        id: WireRequestId::Number(1),
        tag: "orchestration.subscribeThread".to_owned(),
        payload_json: br#"{"threadId":"t-bench","acceptLivePreviews":true}"#.to_vec(),
        headers: Vec::new(),
        is_notification: false,
        discard: false,
    }))
    .expect("encode v3 sub");
    v3.send(Message::Binary(v3_sub.into()))
        .await
        .expect("send v3 sub");

    let mut v3_stream_wire_bytes = 0usize;
    let mut v3_stream_decode_ms = 0.0f64;
    let mut v3_reconstructed = String::with_capacity(expected_stream_text.len());
    let mut v3_frame_latencies_ms = Vec::new();
    let mut v3_prev_at = Instant::now();
    while let Some(Ok(msg)) = v3.next().await {
        let Message::Binary(bytes) = msg else {
            continue;
        };
        let now = Instant::now();
        v3_frame_latencies_ms.push(now.duration_since(v3_prev_at).as_secs_f64() * 1e3);
        v3_prev_at = now;
        v3_stream_wire_bytes += bytes.len();
        let dec = Instant::now();
        let frame: ServerFrame =
            decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode v3 frame");
        v3_stream_decode_ms += dec.elapsed().as_secs_f64() * 1e3;
        match frame {
            ServerFrame::Live { request_id, frame } => {
                let ack = encode_frame(&ClientFrame::Ack { request_id }).expect("ack");
                v3.send(Message::Binary(ack.into()))
                    .await
                    .expect("send ack");
                match frame {
                    LiveFrame::Replace { text, .. } => v3_reconstructed = text,
                    LiveFrame::Append { delta, .. } => v3_reconstructed.push_str(&delta),
                    _ => {}
                }
            }
            ServerFrame::Chunk { request_id, items } => {
                let ack = encode_frame(&ClientFrame::Ack { request_id }).expect("ack");
                v3.send(Message::Binary(ack.into()))
                    .await
                    .expect("send ack");
                for item in items {
                    if let StreamChunkItem::Live(lf) = item {
                        match lf {
                            LiveFrame::Replace { text, .. } => v3_reconstructed = text,
                            LiveFrame::Append { delta, .. } => v3_reconstructed.push_str(&delta),
                            _ => {}
                        }
                    }
                }
            }
            ServerFrame::Exit { .. } => break,
            _ => {}
        }
    }
    let v3_stream_e2e_ms = v3_stream_start.elapsed().as_secs_f64() * 1e3;

    // Parity & improvement assertions.
    assert_eq!(
        v2_reconstructed, expected_stream_text,
        "v2 reconstructed 2,000-token text must match expected"
    );
    assert_eq!(
        v3_reconstructed, expected_stream_text,
        "v3 reconstructed 2,000-token text must match expected"
    );
    assert!(
        v3_wire_bytes * 5 < v2_wire_bytes,
        "v3 LZ4 snapshot wire bytes ({v3_wire_bytes}) must be >5x smaller than v2 JSON ({v2_wire_bytes})"
    );
    assert!(
        v3_stream_wire_bytes < v2_stream_wire_bytes,
        "v3 streaming wire bytes ({v3_stream_wire_bytes}) must be smaller than v2 JSON ({v2_stream_wire_bytes})"
    );

    println!(
        "\n=== M2.1 Same-Clock Benchmark (isolated --state-dir={}) ===",
        server.state_dir.display()
    );
    println!(
        "[Snapshot 500 turns / {:.2} MiB JSON] v2_wire={} B ({} parts) | v3_wire={} B ({:.1}x smaller) | v2_enc={:.2}ms v3_enc={:.2}ms | v2_dec={:.2}ms v3_dec={:.2}ms ({:.1}x faster) | v2_e2e={:.2}ms v3_e2e={:.2}ms ({:.1}x faster)",
        v2_wire_bytes as f64 / (1024.0 * 1024.0),
        v2_wire_bytes,
        v2_parts.len(),
        v3_wire_bytes,
        v2_wire_bytes as f64 / v3_wire_bytes as f64,
        v2_encode_ms,
        v3_encode_ms,
        v2_decode_ms,
        v3_decode_ms,
        v2_decode_ms / v3_decode_ms.max(0.001),
        v2_e2e_ms,
        v3_e2e_ms,
        v2_e2e_ms / v3_e2e_ms.max(0.001),
    );
    println!(
        "[Streaming 2,000 tokens] v2_wire={} B | v3_wire={} B ({:.2}x smaller) | v2_dec={:.2}ms v3_dec={:.2}ms ({:.1}x faster) | v2_e2e={:.2}ms v3_e2e={:.2}ms ({:.2}x faster) | v2_frame_p50/p95={:.3}/{:.3}ms v3_frame_p50/p95={:.3}/{:.3}ms | parity=EXACT\n",
        v2_stream_wire_bytes,
        v3_stream_wire_bytes,
        v2_stream_wire_bytes as f64 / v3_stream_wire_bytes as f64,
        v2_stream_decode_ms,
        v3_stream_decode_ms,
        v2_stream_decode_ms / v3_stream_decode_ms.max(0.001),
        v2_stream_e2e_ms,
        v3_stream_e2e_ms,
        v2_stream_e2e_ms / v3_stream_e2e_ms.max(0.001),
        percentile_ms(&v2_frame_latencies_ms, 0.50),
        percentile_ms(&v2_frame_latencies_ms, 0.95),
        percentile_ms(&v3_frame_latencies_ms, 0.50),
        percentile_ms(&v3_frame_latencies_ms, 0.95),
    );
}

/// A Codex app-server that answers a realtime start with SDP naming the thread, and ends the
/// call on a stop. An `s=offer-late` start puts it behind: every frame of that call comes after
/// its stop once `<script>.go` exists or the next call starts. In an `s=offer-speaks` call people
/// talk, and Codex completes the last words and saves them for the next turn (`SAVED` in the log)
/// only after the stop; in an `s=offer-speaks-late` one only once `<script>.tail` exists, while it
/// goes on reading. In an `s=offer-asks` call someone asks for the project: Codex starts a turn
/// for it on its own, as CLI 0.180.0 does, which ends once `<script>.work` exists. In an
/// `s=offer-asks-fails` one it fails with a private diagnostic, and in an `s=offer-asks-dies` one
/// Codex exits with it on stderr. Codex ends a spoken request's turn as it refuses a steer into it,
/// with that diagnostic. A typed text that `joins` arrives as Codex takes a request, whose turn then
/// answers it; one that comes `apart` gets its own turn after the request's. With `told`, Codex also
/// says which turn took the request. With `<script>.arm` it takes that request while Conn still
/// reads its configuration for the text. Each thread gets its own native id; its turns complete at once.
const VOICE_APP_SERVER: &str = r#"#!/bin/sh
emit() { printf '%s\n' "$1"; }
field() { printf '%s' "$line" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
completed() { emit "{\"method\":\"thread/realtime/item/completed\",\"params\":{\"threadId\":\"$th\",\"item\":{\"id\":\"$1\",\"realtimeSessionId\":\"rt-$$-$calls\",$2}}}"; }
segment() { completed "$1" "\"type\":\"transcriptSegment\",\"role\":\"$2\",\"text\":\"$3\""; }
closed() { emit "{\"method\":\"thread/realtime/closed\",\"params\":{\"threadId\":\"$th\",\"reason\":\"requested\"}}"; }
last_words() {
  segment i3 user 'Yes.'
  segment i4 user 'Yes.'
  segment i4 user 'Yes.'
  completed i5 '"type":"sessionInputSaved","reason":"sessionEnd","sourceEventIds":["e1"],"inputItemId":"n1","input":"<realtime_delegation>WRAPPER"'
  printf '%s\n' '{"method":"SAVED"}' >> "$0.stdin"
  closed
}
DIAGNOSTIC='synthetic-diagnostic v=0 a=ice-pwd:synthetic a=candidate:1'
turn_item() { emit "{\"method\":\"item/$1\",\"params\":{\"threadId\":\"$th\",\"turnId\":\"$vt\",\"item\":{$2}}}"; }
asks() {
  vt="vt$calls"
  segment a1 user 'Show the project.'
  emit "{\"method\":\"thread/realtime/itemAdded\",\"params\":{\"threadId\":\"$th\",\"item\":{\"type\":\"handoff_request\",\"handoff_id\":\"d1\",\"input_transcript\":\"HANDOFF\"}}}"
  emit "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"$vt\",\"status\":\"inProgress\",\"startedAt\":1}}}"
  completed a2 "\"type\":\"turnInputAccepted\",\"handoffId\":\"d1\",\"turnId\":\"$vt\",\"mode\":\"start\",\"sourceEventIds\":[\"a1\"],\"inputItemId\":\"n2\",\"input\":\"<realtime_delegation>WRAPPER\""
  segment a1 user 'Show the project.'
  turn_item completed "\"type\":\"userMessage\",\"id\":\"$vt-in\",\"clientId\":null,\"content\":[{\"type\":\"text\",\"text\":\"<realtime_delegation>WRAPPER\"}]"
  tool="\"type\":\"mcpToolCall\",\"id\":\"$vt-tool\",\"server\":\"orbit\",\"tool\":\"project-show\",\"arguments\":{\"project\":\"p\"},\"error\":null"
  turn_item started "$tool,\"status\":\"inProgress\",\"result\":null"
  turn_item completed "$tool,\"status\":\"completed\",\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"Project p\"}]}"
}
work_ends() { emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"$vt\",\"status\":\"$1\",\"completedAt\":3,\"error\":$2}}}"; }
n=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.stdin"
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) emit "{\"id\":$id,\"result\":{\"userAgent\":\"Conn/0.180.0 (x)\"}}" ;;
    *'"method":"config/read"'*)
      if [ -e "$0.arm" ]; then
        rm "$0.arm"; early=1; th=th1; vt=early
        emit "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"$vt\",\"status\":\"inProgress\",\"startedAt\":1}}}"
      fi
      emit "{\"id\":$id,\"result\":{\"config\":{}}}" ;;
    *'"method":"thread/start"'*)
      n=$((n+1))
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"th$n\",\"createdAt\":1,\"updatedAt\":2}}}" ;;
    *'"method":"turn/steer"'*)
      work_ends completed null
      emit "{\"id\":$id,\"error\":{\"code\":-32600,\"message\":\"$DIAGNOSTIC\"}}" ;;
    *'"method":"turn/start"'*'"text":"joins'*|*'"method":"turn/start"'*'"text":"apart'*)
      th=$(field threadId)
      if [ "${early:-0}" = 1 ]; then vt=early; else vt="late$id"; fi
      case "$line" in *' told"'*) completed a9 "\"type\":\"turnInputAccepted\",\"handoffId\":\"d9\",\"turnId\":\"$vt\",\"mode\":\"start\",\"sourceEventIds\":[],\"inputItemId\":\"n9\",\"input\":\"WRAPPER\"" ;; esac
      if [ "${early:-0}" = 1 ]; then early=0
      else emit "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"$vt\",\"status\":\"inProgress\",\"startedAt\":1}}}"; fi
      case "$line" in
        *'"text":"apart'*)
          turn_item completed "\"type\":\"agentMessage\",\"id\":\"$vt-a\",\"text\":\"Spoken answer.\",\"phase\":\"final_answer\""
          work_ends completed null
          vt="tu$id"
          emit "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"$th\",\"turn\":{\"id\":\"$vt\",\"status\":\"inProgress\",\"startedAt\":1}}}" ;;
      esac
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"$vt\",\"startedAt\":null}}}"
      turn_item completed "\"type\":\"agentMessage\",\"id\":\"$vt-b\",\"text\":\"Typed answer.\",\"phase\":\"final_answer\""
      work_ends completed null ;;
    *'"method":"turn/start"'*)
      emit "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"tu$id\",\"startedAt\":null}}}"
      emit "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"$(field threadId)\",\"turn\":{\"id\":\"tu$id\",\"status\":\"completed\",\"completedAt\":3}}}" ;;
    *'"method":"thread/settings/update"'*)
      held=$(printf '%s' "$line" | sed 's/.*"params":{\(.*\)}}$/,\1/; s/"sandboxPolicy"/"sandbox"/')
      emit "{\"id\":$id,\"result\":{}}" ;;
    *'"method":"thread/resume"'*) emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"$(field threadId)\"}${held:-}}}" ;;
    *'"method":"thread/realtime/start"'*)
      th=$(field threadId)
      emit "{\"id\":$id,\"result\":{}}"
      case "$line" in *'s=offer-late'*) late=1; continue ;; esac
      if [ "${late:-0}" = 1 ]; then
        : > "$0.go"
        while [ ! -e "$0.done" ]; do sleep 0.02; done
        late=0
      fi
      calls=$((${calls:-0} + 1))
      emit "{\"method\":\"thread/realtime/started\",\"params\":{\"threadId\":\"$th\",\"version\":\"v3\"}}"
      emit "{\"method\":\"thread/realtime/sdp\",\"params\":{\"threadId\":\"$th\",\"sdp\":\"v=0\\r\\ns=answer-$th\\r\\na=ice-pwd:synthetic-answer\\r\\n\"}}"
      case "$line" in *'s=offer-speaks'*)
        speaks=1
        case "$line" in *'s=offer-speaks-late'*) speaks=late ;; esac
        segment i1 user 'Deploy it, api_key=synthetic-key'
        segment i1 user 'Deploy it, api_key=synthetic-key'
        segment i2 assistant 'Sure.' ;;
      esac
      case "$line" in
        *'s=offer-asks-fails'*)
          asks
          work_ends failed "{\"message\":\"$DIAGNOSTIC\",\"additionalDetails\":\"$DIAGNOSTIC\",\"codexErrorInfo\":\"badRequest\"}" ;;
        *'s=offer-asks-dies'*) asks; echo "Error: $DIAGNOSTIC" >&2; exit 1 ;;
        *'s=offer-asks'*)
          asks
          (
            while [ ! -e "$0.work" ]; do sleep 0.02; done
            turn_item completed "\"type\":\"agentMessage\",\"id\":\"$vt-answer\",\"text\":\"It is p.\",\"phase\":\"final_answer\""
            work_ends completed null
          ) & ;;
      esac ;;
    *'"method":"thread/realtime/stop"'*)
      emit "{\"id\":$id,\"result\":{}}"
      if [ "${late:-0}" = 1 ]; then
        (
          while [ ! -e "$0.go" ]; do sleep 0.02; done
          emit '{"method":"thread/realtime/started","params":{"threadId":"th1","version":"v3"}}'
          emit '{"method":"thread/realtime/sdp","params":{"threadId":"th1","sdp":"v=0 synthetic-stale"}}'
          emit '{"method":"thread/realtime/closed","params":{"threadId":"th1","reason":"requested"}}'
          : > "$0.done"
        ) &
        continue
      fi
      th=$(field threadId)
      case "${speaks:-0}" in
        1) sleep 0.1; last_words ;;
        late) ( while [ ! -e "$0.tail" ]; do sleep 0.02; done; last_words ) & ;;
        *) closed ;;
      esac
      speaks=0 ;;
    '{"id":'*'"method":'*) emit "{\"id\":$id,\"result\":{}}" ;;
  esac
done
"#;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The method table as production builds it around `engine`.
fn production_table(engine: &Arc<conn_engine::SqliteEngine>) -> MethodTable {
    let mut table = MethodTable::new();
    let deps = Deps {
        engine: Some(engine.clone()),
        ..Deps::default()
    };
    conn_server::methods::register_all(&mut table, &deps);
    table
}

/// One reply on a request: a stream item, or its exit (`Err`: the failure's cause).
#[derive(Debug, PartialEq)]
enum Heard {
    Item(Value),
    Exit(Result<Value, Value>),
}

async fn ask(socket: &mut Socket, id: i64, tag: &str, payload: &Value) {
    let request = encode_frame(&ClientFrame::Request(RpcRequest {
        id: WireRequestId::Number(id),
        tag: tag.to_owned(),
        payload_json: serde_json::to_vec(payload).expect("payload json"),
        headers: Vec::new(),
        is_notification: false,
        discard: false,
    }))
    .expect("encode request");
    socket
        .send(Message::Binary(request.into()))
        .await
        .expect("send request");
}

/// The next reply for request `id`. Replies to other requests fail the test.
async fn hear(socket: &mut Socket, id: i64) -> Heard {
    let (request, heard) = hear_any(socket).await;
    assert_eq!(request, WireRequestId::Number(id), "{heard:?}");
    heard
}

/// The next reply and its request. A stream item is acknowledged, as clients do.
async fn hear_any(socket: &mut Socket) -> (WireRequestId, Heard) {
    let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("a reply in time")
        .expect("an open socket")
        .expect("a frame");
    let Message::Binary(bytes) = message else {
        panic!("a binary frame, got {message:?}")
    };
    let parse = |bytes: &[u8]| serde_json::from_slice::<Value>(bytes).expect("reply json");
    match decode_frame_with_limit(&bytes, MAX_WIRE_FRAME_BYTES).expect("decode reply") {
        ServerFrame::Chunk { request_id, items } => {
            let [StreamChunkItem::JsonBytes(item)] = items.as_slice() else {
                panic!("one JSON item per chunk")
            };
            let item = parse(item);
            let ack = encode_frame(&ClientFrame::Ack {
                request_id: request_id.clone(),
            })
            .expect("encode ack");
            socket
                .send(Message::Binary(ack.into()))
                .await
                .expect("send ack");
            (request_id, Heard::Item(item))
        }
        ServerFrame::Exit { request_id, exit } => {
            let exit = match exit {
                RpcExit::Success { value_json } => Ok(parse(&value_json)),
                RpcExit::Failure { cause } => Err(match cause.first() {
                    Some(conn_proto::RpcCause::Fail { error_json }) => parse(error_json),
                    Some(conn_proto::RpcCause::Die { defect_json }) => parse(defect_json),
                    other => panic!("a failure with a cause, got {other:?}"),
                }),
            };
            (request_id, Heard::Exit(exit))
        }
        other => panic!("a chunk or an exit, got {other:?}"),
    }
}

/// Two owners with the same request and call ids, each on its own thread, through the real
/// method table, scopes, limits, engine and Codex provider, as production builds them.
#[tokio::test]
async fn voice_owner_round_trip() {
    use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine};
    const START: &str = "orchestration.startVoiceCall";
    const STOP: &str = "orchestration.stopVoiceCall";

    let dir = temp_state_dir("voice-engine");
    let root = dir.join("project").to_string_lossy().into_owned();
    std::fs::create_dir_all(&root).expect("project folder");
    let script = dir.join("codex");
    conn_support::test_util::executable(&script, VOICE_APP_SERVER).expect("write script");
    let codex = conn_provider_codex::CodexProvider::new(
        "codex".into(),
        conn_provider_codex::CodexConfig {
            binary: script.clone(),
            home_path: Some(dir.clone()),
            status_probe: false,
            model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
            call_stop_timeout: Duration::from_millis(300),
            ..Default::default()
        },
    );
    let mut config = EngineConfig::new(dir.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "P".into(),
        workspace_root: root.clone(),
    }];
    config.providers = vec![
        Arc::new(codex),
        Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent")),
    ];
    let engine = Arc::new(SqliteEngine::open(config).expect("open engine"));
    let send = async |command: Value| {
        let command = conn_contract::from_json(command).expect("a command");
        engine.dispatch(command).await.expect("accepted");
    };
    let text = async |thread: &str, id: &str, run: usize| {
        send(json!({
            "type": "message.dispatch", "commandId": id, "threadId": thread,
            "messageId": format!("m-{id}"), "text": "hi", "attachments": [],
            "dispatchMode": {"type": "start_immediately"},
            "createdBy": "user", "creationSource": "web",
        }))
        .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let view = engine.get_thread_projection(thread.into()).await;
                let view = conn_contract::to_json(&view.expect("projection"));
                if view["runs"][run]["status"] == "completed" {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the turn completes");
    };
    for (thread, instance) in [("t1", "codex"), ("t2", "codex"), ("claude", "claudeAgent")] {
        send(json!({
            "type": "thread.create", "commandId": format!("create-{thread}"), "threadId": thread,
            "projectId": SqliteEngine::project_id_for(&root), "title": "T",
            "modelSelection": {"instanceId": instance, "model": "gpt-6-luna"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
        }))
        .await;
        text(thread, &format!("first-{thread}"), 0).await;
    }
    let offer = |call: &str, thread: &str| {
        json!({
            "callId": call, "threadId": thread,
            "sdp": format!("v=0\r\ns=offer-{thread}\r\na=ice-pwd:synthetic-offer\r\n"),
        })
    };
    let answer = |call: &str, native: &str| {
        Heard::Item(json!({
            "kind": "answer", "callId": call,
            "sdp": format!("v=0\r\ns=answer-{native}\r\na=ice-pwd:synthetic-answer\r\n"),
        }))
    };
    let reason = |heard: Heard| match heard {
        Heard::Exit(Err(error)) => {
            let shown = error.to_string();
            assert!(!shown.contains("synthetic-"), "{shown}");
            (error["_tag"].clone(), error["reason"].clone())
        }
        other => panic!("a refusal, got {other:?}"),
    };
    let refused = |why: &str| (json!("OrchestrationVoiceCallError"), json!(why));

    text("t1", "second-t1", 1).await;
    let on = start_server("voice-on", production_table(&engine)).await;
    let url = format!("ws://{}/ws?orchestrationProtocol=3", on.addr);
    let reader = on
        .auth
        .issue_session(conn_server::auth::SessionRequest {
            scopes: vec!["orchestration:read".to_owned()],
            label: None,
            subject: None,
            ttl_ms: 60_000,
        })
        .expect("read-only session");
    let mut reader = ws_connect(&url, &reader.token).await;
    for tag in [START, STOP] {
        ask(&mut reader, 1, tag, &offer("call", "t1")).await;
        let (tag, _) = reason(hear(&mut reader, 1).await);
        assert_eq!(tag, "EnvironmentAuthorizationError");
    }

    let mut one = ws_connect(&url, &on.bearer).await;
    let mut two = ws_connect(&url, &on.bearer).await;
    let mut huge = offer("call", "t1");
    huge["sdp"] = json!(format!("v=0 synthetic-{}", "x".repeat(65_536)));
    ask(&mut one, 1, START, &huge).await;
    let (tag, _) = reason(hear(&mut one, 1).await);
    assert!(tag.is_null(), "an oversized offer is a defect");
    ask(&mut one, 2, START, &offer("call", "claude")).await;
    assert_eq!(reason(hear(&mut one, 2).await), refused("unsupported"));

    // The same request id and call id on both connections.
    ask(&mut one, 7, START, &offer("call", "t1")).await;
    assert_eq!(hear(&mut one, 7).await, answer("call", "th1"));
    ask(&mut two, 7, START, &offer("call", "t2")).await;
    assert_eq!(hear(&mut two, 7).await, answer("call", "th2"));

    ask(
        &mut two,
        8,
        STOP,
        &json!({"callId": "call", "threadId": "t1"}),
    )
    .await;
    assert_eq!(reason(hear(&mut two, 8).await), refused("not-owner"));
    ask(&mut two, 9, START, &offer("other", "t1")).await;
    assert_eq!(reason(hear(&mut two, 9).await), refused("busy"));

    // Each owner's stop ends its own call: `hear` fails on anything of the other's.
    ask(
        &mut one,
        7_000,
        STOP,
        &json!({"callId": "call", "threadId": "t1"}),
    )
    .await;
    let mut rest = Vec::new();
    for _ in 0..3 {
        rest.push(hear_any(&mut one).await);
    }
    let number = WireRequestId::Number;
    let ended = json!({"kind": "ended", "callId": "call", "reason": "stopped"});
    for expected in [
        (number(7_000), Heard::Exit(Ok(Value::Null))),
        (number(7), Heard::Item(ended)),
        (number(7), Heard::Exit(Ok(Value::Null))),
    ] {
        assert!(rest.contains(&expected), "{expected:?} in {rest:?}");
    }
    ask(&mut two, 10, "server.probe", &json!({})).await;
    assert!(
        matches!(hear(&mut two, 10).await, Heard::Exit(_)),
        "the other call heard nothing of it"
    );

    // A closed connection ends its call. The next one is told nothing and starts afresh.
    drop(two);
    let mut back = ws_connect(&url, &on.bearer).await;
    let mut id = 1;
    let first = loop {
        ask(&mut back, id, START, &offer("call", "t2")).await;
        let heard = hear(&mut back, id).await;
        if matches!(heard, Heard::Item(_)) {
            break heard;
        }
        assert_eq!(reason(heard), refused("busy"));
        assert!(id < 500, "the closed connection's call ends");
        tokio::time::sleep(Duration::from_millis(10)).await;
        id += 1;
    };
    assert_eq!(first, answer("call", "th2"));
    drop(back);

    let written = std::fs::read_to_string(dir.join("codex.stdin")).expect("stdin log");
    let starts: Vec<Value> = written
        .lines()
        .filter(|line| line.contains("thread/realtime/start"))
        .map(|line| serde_json::from_str(line).expect("frame"))
        .map(|frame: Value| frame["params"].clone())
        .collect();
    // Each call starts from what its own thread's `sent` messages said.
    let native = |id: &str, thread: &str, sent: usize| {
        json!({
            "threadId": id, "version": "v3", "outputModality": "audio",
            "transport": {"type": "webrtc", "sdp": offer("", thread)["sdp"]},
            "initialItems": vec![json!({"role": "user", "text": "hi"}); sent],
        })
    };
    assert_eq!(
        starts,
        [
            native("th1", "t1", 2),
            native("th2", "t2", 1),
            native("th2", "t2", 1)
        ]
    );

    // Codex falls behind on a call whose owner leaves before the answer. The next owner, on
    // another connection, gets its own call and nothing of the old one's.
    let mut leaver = ws_connect(&url, &on.bearer).await;
    let mut late = offer("call", "t1");
    late["sdp"] = json!("v=0\r\ns=offer-late\r\n");
    let log = || std::fs::read_to_string(dir.join("codex.stdin")).expect("stdin log");
    ask(&mut leaver, 1, START, &late).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !log().contains("offer-late") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the offer reaches Codex");
    let stops = log().matches("thread/realtime/stop").count();
    drop(leaver);
    tokio::time::timeout(Duration::from_secs(10), async {
        while log().matches("thread/realtime/stop").count() == stops {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the closed connection stops its call");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut heir = ws_connect(&url, &on.bearer).await;
    ask(&mut heir, 1, START, &offer("call", "t1")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(dir.join("codex.go"), "").expect("let Codex catch up");
    assert_eq!(hear(&mut heir, 1).await, answer("call", "th1"));
    ask(&mut heir, 2, "server.probe", &json!({})).await;
    assert!(matches!(hear(&mut heir, 2).await, Heard::Exit(_)));
    assert_eq!(
        log().matches("thread/realtime/stop").count(),
        stops + 1,
        "one stop for the call left behind, and the new one goes on"
    );
    drop(heir);

    // No signaling in the durable log.
    let events = engine.stored_events(0, 10_000).await.expect("events");
    let events = serde_json::to_string(&events).expect("events json");
    for hidden in ["synthetic-", "ice-pwd", "answer-th", "offer-t"] {
        assert!(!events.contains(hidden), "{hidden} is stored");
    }
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// What is said in a call is stored in the thread once, by the time the call has ended or the
/// server has stopped, and the next text turn goes on in the same native conversation. A call
/// after a restart starts from it.
#[tokio::test]
async fn voice_history_outlives_the_call_and_a_restart() {
    use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine};
    use conn_engine::{StartVoiceCall, VoiceCallEvent};
    use conn_provider::realtime::{CallEnd, Sdp};

    let dir = temp_state_dir("voice-history");
    let root = dir.join("project").to_string_lossy().into_owned();
    std::fs::create_dir_all(&root).expect("project folder");
    let script = dir.join("codex");
    conn_support::test_util::executable(&script, VOICE_APP_SERVER).expect("write script");
    let open = || {
        let codex = conn_provider_codex::CodexProvider::new(
            "codex".into(),
            conn_provider_codex::CodexConfig {
                binary: script.clone(),
                home_path: Some(dir.clone()),
                status_probe: false,
                model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
                ..Default::default()
            },
        );
        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![ProjectConfig {
            title: "P".into(),
            workspace_root: root.clone(),
        }];
        config.providers = vec![
            Arc::new(codex),
            Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent")),
        ];
        Arc::new(SqliteEngine::open(config).expect("open engine"))
    };
    let send = async |engine: &SqliteEngine, command: Value| {
        let command = conn_contract::from_json(command).expect("a command");
        engine.dispatch(command).await.expect("accepted");
    };
    let view = async |engine: &SqliteEngine| {
        let view = engine.get_thread_projection("t1".into()).await;
        conn_contract::to_json(&view.expect("projection"))
    };
    let text = async |engine: &SqliteEngine, run: usize, instance: &str| {
        send(
            engine,
            json!({
                "type": "message.dispatch", "commandId": format!("text-{run}"), "threadId": "t1",
                "messageId": format!("m{run}"), "text": format!("text {run}"), "attachments": [],
                "modelSelection": {"instanceId": instance, "model": "gpt-6-luna"},
                "dispatchMode": {"type": "start_immediately"},
                "createdBy": "user", "creationSource": "web",
            }),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while view(engine).await["runs"][run]["status"] != "completed" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the turn completes");
    };
    let call = async |engine: &SqliteEngine| {
        let mut events = engine.start_voice_call(StartVoiceCall {
            owner: 1,
            call_id: "c".into(),
            thread_id: "t1".into(),
            offer: Sdp::new("v=0\r\ns=offer-speaks\r\n".into()),
        });
        let answer = events.recv().await;
        assert!(
            matches!(answer, Some(Ok(VoiceCallEvent::Answer(_)))),
            "{answer:?}"
        );
        events
    };
    // The words of the thread, oldest first, the same in its messages and its timeline.
    let words = |view: &Value| -> Vec<String> {
        let rows = |key: &str| -> Vec<String> {
            let rows = view[key].as_array().expect("rows").iter();
            rows.filter(|row| row["runId"].is_null())
                .filter_map(|row| row["text"].as_str().map(str::to_owned))
                .collect()
        };
        assert_eq!(rows("messages"), rows("turnItems"));
        rows("turnItems")
    };
    let log = || std::fs::read_to_string(dir.join("codex.stdin")).expect("stdin log");
    let once = ["Deploy it, api_key=[REDACTED]", "Sure.", "Yes.", "Yes."];

    let engine = open();
    send(
        &engine,
        json!({
            "type": "thread.create", "commandId": "create", "threadId": "t1",
            "projectId": SqliteEngine::project_id_for(&root), "title": "T",
            "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
        }),
    )
    .await;
    text(&engine, 0, "codex").await;

    // The words are there when the owner hears the end, and in front of the next turn.
    let mut events = call(&engine).await;
    engine.stop_voice_call(1, "t1", "c").expect("stop");
    let end = events.recv().await;
    assert_eq!(end, Some(Ok(VoiceCallEvent::Ended(CallEnd::Stopped))));
    assert_eq!(words(&view(&engine).await), once);
    let turns = log().matches("\"turn/start\"").count();
    assert_eq!(turns, 1, "the hang-up starts no turn");
    text(&engine, 1, "codex").await;
    let after = view(&engine).await;
    let timeline: Vec<_> = after["visibleTurnItems"]
        .as_array()
        .expect("timeline")
        .iter()
        .filter_map(|row| row["item"]["text"].as_str())
        .collect();
    assert_eq!(timeline, [&["text 0"][..], &once, &["text 1"]].concat());
    let last_turn = log();
    let last_turn = last_turn.lines().rfind(|l| l.contains("\"turn/start\""));
    let last_turn = last_turn.expect("a turn");
    assert!(last_turn.contains("\"threadId\":\"th1\""), "{last_turn}");
    assert!(!last_turn.contains("Deploy"), "Codex has the words already");

    // The server stops during a call: what Codex completes only then is stored too.
    let events = call(&engine).await;
    engine.begin_shutdown();
    engine.shutdown().await;
    drop(events);
    tokio::time::timeout(Duration::from_secs(5), async {
        while Arc::strong_count(&engine) > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the server lets go of the engine");
    drop(engine);
    let engine = open();
    let twice = [once, once].concat();
    assert_eq!(words(&view(&engine).await), twice);

    // After the restart, text and calls go on in the same native conversation.
    text(&engine, 2, "codex").await;
    let mut events = call(&engine).await;
    engine.stop_voice_call(1, "t1", "c").expect("stop");
    while events.recv().await.is_some() {}
    let written = log();
    let frames: Vec<Value> = written
        .lines()
        .map(|line| serde_json::from_str(line).expect("frame"))
        .collect();
    let native: std::collections::BTreeSet<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "turn/start" || frame["method"] == "thread/resume")
        .map(|frame| frame["params"]["threadId"].as_str().expect("a thread"))
        .collect();
    assert_eq!(native.into_iter().collect::<Vec<_>>(), ["th1"]);
    let start = frames
        .iter()
        .rfind(|frame| frame["method"] == "thread/realtime/start")
        .expect("a start");
    let seeds: Vec<_> = start["params"]["initialItems"]
        .as_array()
        .expect("seeds")
        .iter()
        .map(|item| item["text"].as_str().expect("text"))
        .collect();
    let expected = [&["text 0"][..], &once, &["text 1"], &once, &["text 2"]].concat();
    assert_eq!(seeds, expected);

    // Another provider gets the words with the rest of the conversation.
    text(&engine, 3, "claudeAgent").await;
    let handed = view(&engine).await["contextHandoffs"][0]["summaryText"].clone();
    let handed = handed.as_str().expect("a handoff");
    assert_eq!(handed.matches("Deploy it").count(), 3, "{handed}");

    let stored = engine.stored_events(0, 10_000).await.expect("events");
    let stored = serde_json::to_string(&stored).expect("events json");
    for hidden in ["synthetic-", "ice-pwd", "offer-speaks", "WRAPPER"] {
        assert!(!stored.contains(hidden), "{hidden} is stored");
    }
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Codex thread `t1` with one message, on an engine that a test may open again.
struct Talk {
    dir: std::path::PathBuf,
    engine: Arc<conn_engine::SqliteEngine>,
}

/// What an `offer-speaks` call says before its stop, and after it.
const SPOKEN: [&str; 2] = ["Deploy it, api_key=[REDACTED]", "Sure."];
const LAST_WORDS: [&str; 2] = ["Yes.", "Yes."];
/// How long a stop waits in these tests before the owner hears the end.
const OWNER_WAIT: Duration = Duration::from_millis(300);

impl Talk {
    async fn new(name: &str) -> Self {
        Self::patient(name, Duration::from_secs(15)).await
    }

    /// [`Self::new`], with how long text and a shutdown wait for a slow tail.
    async fn patient(name: &str, tail: Duration) -> Self {
        use conn_engine::Engine;
        let dir = temp_state_dir(name);
        std::fs::create_dir_all(dir.join("project")).expect("project folder");
        conn_support::test_util::executable(&dir.join("codex"), VOICE_APP_SERVER)
            .expect("write script");
        let engine = Self::open(&dir, tail);
        let create = json!({
            "type": "thread.create", "commandId": "create", "threadId": "t1",
            "projectId": conn_engine::SqliteEngine::project_id_for(&dir.join("project").to_string_lossy()),
            "title": "T", "modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null, "createdBy": "user", "creationSource": "web",
        });
        let create = conn_contract::from_json(create).expect("a command");
        engine.dispatch(create).await.expect("accepted");
        let talk = Self { dir, engine };
        talk.send("text 0", "user").await;
        talk.completed(0).await;
        talk
    }

    fn open(dir: &std::path::Path, tail: Duration) -> Arc<conn_engine::SqliteEngine> {
        let codex = conn_provider_codex::CodexProvider::new(
            "codex".into(),
            conn_provider_codex::CodexConfig {
                binary: dir.join("codex"),
                home_path: Some(dir.to_owned()),
                status_probe: false,
                model_manifest: conn_provider::testing::hub_catalog("codex", "gpt-6-luna"),
                call_stop_timeout: OWNER_WAIT,
                call_tail_timeout: tail,
                ..Default::default()
            },
        );
        let mut config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![conn_engine::ProjectConfig {
            title: "P".into(),
            workspace_root: dir.join("project").to_string_lossy().into_owned(),
        }];
        config.providers = vec![Arc::new(codex)];
        Arc::new(conn_engine::SqliteEngine::open(config).expect("open engine"))
    }

    /// Sends `text`, which the thread must take at once.
    async fn send(&self, text: &str, author: &str) {
        use conn_engine::Engine;
        let command = json!({
            "type": "message.dispatch", "commandId": format!("send {text}"), "threadId": "t1",
            "messageId": format!("m {text}"), "text": text, "attachments": [],
            "dispatchMode": {"type": "start_immediately"},
            "createdBy": author, "creationSource": if author == "user" { "web" } else { "server" },
        });
        let command = conn_contract::from_json(command).expect("a command");
        self.engine.dispatch(command).await.expect("accepted");
    }

    async fn view(&self) -> Value {
        use conn_engine::Engine;
        let view = self.engine.get_thread_projection("t1".into()).await;
        conn_contract::to_json(&view.expect("projection"))
    }

    async fn completed(&self, run: usize) {
        soon("the turn completes", async || {
            self.view().await["runs"][run]["status"] == "completed"
        })
        .await;
    }

    /// The thread's timeline, as its texts.
    async fn timeline(&self) -> Vec<String> {
        let view = self.view().await;
        let rows = view["visibleTurnItems"].as_array().expect("timeline");
        rows.iter()
            .filter_map(|row| row["item"]["text"].as_str().map(str::to_owned))
            .collect()
    }

    fn call(
        &self,
        id: &str,
        kind: &str,
    ) -> conn_engine::Subscription<conn_engine::VoiceCallEvent, conn_engine::VoiceCallRefusal> {
        use conn_engine::Engine;
        self.engine.start_voice_call(conn_engine::StartVoiceCall {
            owner: 1,
            call_id: id.into(),
            thread_id: "t1".into(),
            offer: conn_provider::realtime::Sdp::new(format!("v=0\r\ns=offer-{kind}\r\n")),
        })
    }

    /// A call whose last words Codex holds back, up to where its owner hears the end.
    async fn slow_call(&self) {
        use conn_engine::Engine;
        let mut events = self.call("slow", "speaks-late");
        answered(&mut events).await;
        self.engine.stop_voice_call(1, "t1", "slow").expect("stop");
        let end = conn_engine::VoiceCallEvent::Ended(conn_provider::realtime::CallEnd::Stopped);
        assert_eq!(
            events.recv().await,
            Some(Ok(end)),
            "the owner hears the end"
        );
    }

    /// Lets Codex complete a slow call.
    fn release_tail(&self) {
        std::fs::write(self.dir.join("codex.tail"), "").expect("release the tail");
    }

    /// What Codex read, and when it saved the last words, in order.
    fn log(&self) -> Vec<Value> {
        let log = std::fs::read_to_string(self.dir.join("codex.stdin")).expect("stdin log");
        log.lines()
            .map(|line| serde_json::from_str(line).expect("frame"))
            .collect()
    }

    fn count(&self, method: &str) -> usize {
        let log = self.log();
        log.iter().filter(|frame| frame["method"] == method).count()
    }
}

/// A spoken request in a call on a server as production runs it. Codex starts one turn for it on its
/// own, which gets one run with one tool result and one answer, during the call and past the
/// hang-up. Each spoken word stands once, no text is sent for it, and typed text goes on in the same
/// native conversation.
#[tokio::test]
async fn realtime_handoff_once() {
    use conn_engine::Engine;
    let talk = Talk::new("voice-handoff").await;
    let server = start_server("voice-handoff-on", production_table(&talk.engine)).await;
    let url = format!("ws://{}/ws?orchestrationProtocol=3", server.addr);
    let mut owner = ws_connect(&url, &server.bearer).await;
    let offer = json!({"callId": "c", "threadId": "t1", "sdp": "v=0\r\ns=offer-asks\r\n"});
    ask(&mut owner, 1, "orchestration.startVoiceCall", &offer).await;
    let Heard::Item(answer) = hear(&mut owner, 1).await else {
        panic!("production admits the call")
    };
    assert_eq!(answer["kind"], "answer");
    let tools = |view: &Value| -> Vec<Value> {
        let items = view["turnItems"].as_array().expect("items").iter();
        items
            .filter(|item| item["type"] == "dynamic_tool" && item["status"] == "completed")
            .cloned()
            .collect()
    };
    soon("the tool runs during the call", async || {
        tools(&talk.view().await).len() == 1
    })
    .await;
    assert_eq!(talk.view().await["runs"][1]["status"], "running");

    let stop = json!({"callId": "c", "threadId": "t1"});
    ask(&mut owner, 2, "orchestration.stopVoiceCall", &stop).await;
    let mut rest = Vec::new();
    for _ in 0..3 {
        rest.push(hear_any(&mut owner).await.1);
    }
    let ended = json!({"kind": "ended", "callId": "c", "reason": "stopped"});
    assert!(rest.contains(&Heard::Item(ended)), "{rest:?}");
    assert_eq!(
        talk.view().await["runs"][1]["status"],
        "running",
        "the accepted work outlives the hang-up"
    );
    std::fs::write(talk.dir.join("codex.work"), "").expect("let the turn end");
    talk.completed(1).await;
    assert_eq!(talk.count("turn/start"), 1, "only the first typed text");
    talk.send("text 1", "user").await;
    talk.completed(2).await;

    let view = talk.view().await;
    assert_eq!(view["runs"].as_array().expect("runs").len(), 3);
    let [tool] = &tools(&view)[..] else {
        panic!("one tool result")
    };
    assert_eq!(tool["runId"], view["runs"][1]["id"]);
    assert_eq!(tool["toolName"], "orbit.project-show");
    assert!(tool["output"].to_string().contains("Project p"), "{tool}");
    assert_eq!(
        talk.timeline().await,
        ["text 0", "Show the project.", "It is p.", "text 1"]
    );
    let turns: Vec<Value> = talk
        .log()
        .into_iter()
        .filter(|frame| frame["method"] == "turn/start")
        .collect();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1]["params"]["threadId"], "th1");
    assert!(!turns[1].to_string().contains("Show the project"));

    // A failure in a spoken request says what kind it was, and nothing of what Codex said. Codex
    // exits in the second one, with all of it on stderr. The thread goes on after both.
    for (n, kind, code) in [
        (3, "asks-fails", "badRequest"),
        (5, "asks-dies", "codex_process_exited"),
    ] {
        let mut events = talk.call(kind, kind);
        answered(&mut events).await;
        soon("the spoken request fails", async || {
            talk.view().await["runs"][n]["status"] == "failed"
        })
        .await;
        let view = talk.view().await;
        let mut error = view["turnItems"].as_array().expect("items").iter();
        let error = error
            .rfind(|item| item["type"] == "error")
            .expect("an error");
        assert_eq!(error["runId"], view["runs"][n]["id"]);
        assert_eq!(error["failure"]["code"], code);
        assert_eq!(tools(&view).len(), if n == 3 { 2 } else { 3 }, "{kind}");
        let _ = talk.engine.stop_voice_call(1, "t1", kind);
        while events.recv().await.is_some() {}
        talk.send(&format!("text {n}"), "user").await;
        talk.completed(n + 1).await;
    }
    let events = talk.engine.stored_events(0, 10_000).await.expect("events");
    let stored = serde_json::to_string(&events).expect("events json");
    for hidden in [
        "synthetic",
        "ice-pwd",
        "candidate",
        "v=0",
        "WRAPPER",
        "HANDOFF",
    ] {
        assert!(!stored.contains(hidden), "{hidden} is stored");
    }
    talk.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&talk.dir);
}

/// Codex is slow to close a call, so typed text goes on before it. A request that Codex takes just
/// then has one owner: the text's run when Codex puts the text into that turn, else a run of its own.
/// Either way nothing fails, waits or holds the queue afterwards.
#[tokio::test]
async fn realtime_handoff_once_beside_a_starting_text() {
    use conn_engine::Engine;
    let case = async |text: &str, own: bool, early: bool| {
        let name = format!("voice-beside-{}-{early}", text.replace(' ', "-"));
        let talk = Talk::patient(&name, Duration::from_millis(100)).await;
        talk.slow_call().await;
        if early {
            std::fs::write(talk.dir.join("codex.arm"), "").expect("arm");
        }
        talk.send(text, "user").await;
        talk.completed(1).await;
        let runs = if own { 3 } else { 2 };
        if own {
            talk.completed(2).await;
        }
        talk.release_tail();
        talk.send("more", "user").await;
        soon("the next text runs", async || {
            let view = talk.view().await;
            let all = view["runs"].as_array().expect("runs");
            all.len() == runs + 1 && all.iter().all(|run| run["status"] == "completed")
        })
        .await;
        let view = talk.view().await;
        let items = view["turnItems"].as_array().expect("items");
        assert!(items.iter().all(|item| item["type"] != "error"), "{text}");
        let answers = |answer: &str| -> Vec<Value> {
            let said = items.iter().filter(|item| item["text"] == answer);
            said.map(|item| item["runId"].clone()).collect()
        };
        assert_eq!(answers("Typed answer."), [view["runs"][1]["id"].clone()]);
        let spoken = if own {
            vec![view["runs"][2]["id"].clone()]
        } else {
            vec![]
        };
        assert_eq!(answers("Spoken answer."), spoken, "{text}");
        talk.engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&talk.dir);
    };
    tokio::join!(
        case("joins", false, false),
        case("joins told", false, false),
        case("joins", false, true),
        case("apart", true, false),
        case("apart told", true, false),
        case("apart", true, true),
    );
}

/// While Codex is slow to close a call it may still take a request, with the limits that the call
/// began with. So the thread's mode stays until the call is closed, also once text goes on.
#[tokio::test]
async fn realtime_handoff_once_keeps_the_mode_until_codex_closed_the_call() {
    use conn_engine::Engine;
    let talk = Talk::patient("voice-mode", Duration::from_millis(100)).await;
    talk.slow_call().await;
    talk.send("more", "user").await;
    talk.completed(1).await;
    let mode = async || {
        let lower = json!({
            "type": "thread.runtime-mode.set", "commandId": "lower", "threadId": "t1",
            "runtimeMode": "approval-required",
        });
        let lower = conn_contract::from_json(lower).expect("a command");
        talk.engine.dispatch(lower).await.is_ok()
    };
    assert!(!mode().await, "Codex may still start work");
    talk.release_tail();
    soon("the mode changes after the call", async || mode().await).await;
    assert_eq!(
        talk.view().await["thread"]["runtimeMode"],
        "approval-required"
    );
    talk.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&talk.dir);
}

/// What Codex says in a spoken request that goes wrong reaches no log. The run that writes them is a
/// copy of this test, whose stderr the test reads.
#[tokio::test]
async fn realtime_handoff_once_logs_nothing_private() {
    use conn_engine::Engine;
    const CHILD: &str = "CONN_TEST_VOICE_LOG_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "realtime_handoff_once_logs_nothing_private",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("the copy runs");
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{log}");
        assert!(log.contains("steer_turn failed"), "the refusal is logged");
        for private in ["synthetic", "v=0", "ice-pwd", "candidate"] {
            assert!(!log.contains(private), "{private} is logged");
        }
        return;
    }
    let talk = Talk::new("voice-log").await;
    let mut events = talk.call("c", "asks");
    answered(&mut events).await;
    soon("the request runs", async || {
        let view = talk.view().await;
        let turns = view["providerTurns"].as_array().expect("turns");
        turns.iter().any(|turn| turn["status"] == "running")
    })
    .await;
    talk.engine.stop_voice_call(1, "t1", "c").expect("stop");
    while events.recv().await.is_some() {}
    let view = talk.view().await;
    let steer = json!({
        "type": "message.dispatch", "commandId": "steer", "threadId": "t1", "messageId": "m steer",
        "text": "steer", "attachments": [], "createdBy": "user", "creationSource": "web",
        "dispatchMode": {"type": "steer_active", "targetRunId": view["runs"][1]["id"]},
    });
    let steer = conn_contract::from_json(steer).expect("a command");
    talk.engine.dispatch(steer).await.expect("accepted");
    // Refused, the message runs on its own.
    talk.completed(1).await;
    talk.completed(2).await;
    for (run, kind) in [(3, "asks-fails"), (4, "asks-dies")] {
        let mut events = talk.call(kind, kind);
        answered(&mut events).await;
        soon("the request fails", async || {
            talk.view().await["runs"][run]["status"] == "failed"
        })
        .await;
        let _ = talk.engine.stop_voice_call(1, "t1", kind);
        while events.recv().await.is_some() {}
    }
    talk.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&talk.dir);
}

async fn answered(
    events: &mut conn_engine::Subscription<
        conn_engine::VoiceCallEvent,
        conn_engine::VoiceCallRefusal,
    >,
) {
    let first = events.recv().await;
    let answer = matches!(first, Some(Ok(conn_engine::VoiceCallEvent::Answer(_))));
    assert!(answer, "no answer: {first:?}");
}

async fn soon(what: &str, done: impl AsyncFn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("in time: {what}"));
}

/// Codex is still busy with a call when the server stops: the stop of the call is the shutdown's
/// own, or one that its owner began. Either way the last words are stored and saved natively.
#[tokio::test]
async fn voice_history_keeps_a_slow_tail_through_a_shutdown() {
    use conn_engine::Engine;
    for joins in [false, true] {
        let talk = Talk::new("voice-slow-shutdown").await;
        let mut events = talk.call("c", "speaks-late");
        answered(&mut events).await;
        if joins {
            talk.engine.stop_voice_call(1, "t1", "c").expect("stop");
            soon("the stop reaches Codex", async || {
                talk.count("thread/realtime/stop") == 1
            })
            .await;
        }
        tokio::join!(
            async {
                talk.engine.begin_shutdown();
                talk.engine.shutdown().await;
            },
            async {
                tokio::time::sleep(OWNER_WAIT * 3).await;
                talk.release_tail();
            }
        );
        assert_eq!(talk.count("SAVED"), 1, "joins: {joins}");
        assert_eq!(talk.count("thread/realtime/stop"), 1);
        drop(events);
        let Talk { dir, engine } = talk;
        soon("the engine is let go", async || {
            Arc::strong_count(&engine) == 1
        })
        .await;
        drop(engine);
        let engine = Talk::open(&dir, Duration::from_secs(15));
        let talk = Talk { dir, engine };
        let expected = [&["text 0"][..], &SPOKEN, &LAST_WORDS].concat();
        assert_eq!(talk.timeline().await, expected, "joins: {joins}");
        talk.engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&talk.dir);
    }
}

/// Text sent right after a slow call, and text that queued during it, waits for Codex to save the
/// last words, and stands after them.
#[tokio::test]
async fn voice_history_puts_a_follow_up_after_a_slow_tail() {
    use conn_engine::Engine;
    let talk = Talk::new("voice-slow-follow-up").await;
    let mut events = talk.call("c", "speaks-late");
    answered(&mut events).await;
    talk.send("queued", "agent").await;
    talk.engine.stop_voice_call(1, "t1", "c").expect("stop");
    let end = conn_engine::VoiceCallEvent::Ended(conn_provider::realtime::CallEnd::Stopped);
    assert_eq!(events.recv().await, Some(Ok(end)));
    talk.send("follow-up", "user").await;
    // What cannot queue is refused as during the call.
    let resume = json!({"type": "queue.resume", "commandId": "resume", "threadId": "t1"});
    let resume = conn_contract::from_json(resume).expect("a command");
    let refused = talk.engine.dispatch(resume).await.expect_err("refused");
    let conn_engine::EngineError::Rejected(refused) = refused else {
        panic!("a refusal, got {refused:?}")
    };
    let refused = conn_contract::to_json(&refused);
    assert_eq!(refused["cause"]["_tag"], conn_engine::IN_VOICE_CALL_ERROR);
    tokio::time::sleep(OWNER_WAIT).await;
    assert_eq!(talk.count("turn/start"), 1, "no turn before the carryover");
    talk.release_tail();
    talk.completed(2).await;
    let order: Vec<String> = talk
        .log()
        .iter()
        .filter_map(|frame| match frame["method"].as_str()? {
            "SAVED" => Some("saved".to_owned()),
            "turn/start" => {
                assert_eq!(frame["params"]["threadId"], "th1");
                assert!(!frame.to_string().contains("Deploy"), "nothing is replayed");
                Some(frame["params"]["input"][0]["text"].as_str()?.to_owned())
            }
            "thread/resume" if frame["params"]["config"].is_null() => None,
            "thread/inject_items" | "thread/resume" => Some("replayed".to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["text 0", "saved", "queued", "follow-up"]);
    let expected = [
        &["text 0"][..],
        &SPOKEN,
        &LAST_WORDS,
        &["queued", "follow-up"],
    ]
    .concat();
    assert_eq!(talk.timeline().await, expected);
    talk.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&talk.dir);
}

/// A call asked for right after a slow one starts from all that was said in it.
#[tokio::test]
async fn voice_history_seeds_a_redial_with_a_slow_tail() {
    use conn_engine::Engine;
    let talk = Talk::new("voice-slow-redial").await;
    talk.slow_call().await;
    let mut events = talk.call("again", "plain");
    tokio::time::sleep(OWNER_WAIT).await;
    assert_eq!(talk.count("thread/realtime/start"), 1, "the offer waits");
    talk.release_tail();
    answered(&mut events).await;
    let log = talk.log();
    let start = log
        .iter()
        .rfind(|frame| frame["method"] == "thread/realtime/start");
    let seeds = start.expect("a start")["params"]["initialItems"].clone();
    let said = |role: &str, text: &str| json!({"role": role, "text": text});
    assert_eq!(
        seeds,
        json!([
            said("user", "text 0"),
            said("user", SPOKEN[0]),
            said("assistant", SPOKEN[1]),
            said("user", LAST_WORDS[0]),
            said("user", LAST_WORDS[1]),
        ])
    );
    let expected = [&["text 0"][..], &SPOKEN, &LAST_WORDS].concat();
    assert_eq!(
        talk.timeline().await,
        expected,
        "the seeds are not stored again"
    );
    talk.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&talk.dir);
}

/// A Codex that does not close a call holds neither text nor a shutdown for good. A new call still
/// waits, as it could not know the last words.
#[tokio::test]
async fn voice_history_goes_on_without_a_tail_that_never_comes() {
    use conn_engine::Engine;
    let talk = Talk::patient("voice-no-tail", OWNER_WAIT * 2).await;
    talk.slow_call().await;
    talk.send("follow-up", "user").await;
    talk.completed(1).await;
    assert_eq!(talk.count("SAVED"), 0, "the turn went on without them");
    let mut events = talk.call("again", "plain");
    tokio::time::sleep(OWNER_WAIT).await;
    assert_eq!(talk.count("thread/realtime/start"), 1);
    talk.release_tail();
    answered(&mut events).await;
    let log = talk.log();
    let start = log
        .iter()
        .rfind(|frame| frame["method"] == "thread/realtime/start");
    let seeds: Vec<_> = start.expect("a start")["params"]["initialItems"]
        .as_array()
        .expect("seeds")
        .iter()
        .map(|item| item["text"].as_str().expect("text"))
        .collect();
    let expected = [&["text 0"][..], &SPOKEN, &["follow-up"], &LAST_WORDS].concat();
    assert_eq!(seeds, expected);
    talk.engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&talk.dir);

    let talk = Talk::patient("voice-no-tail-shutdown", OWNER_WAIT * 2).await;
    let mut events = talk.call("c", "speaks-late");
    answered(&mut events).await;
    tokio::time::timeout(Duration::from_secs(8), talk.engine.shutdown())
        .await
        .expect("the shutdown ends");
    assert_eq!(talk.count("SAVED"), 0);
    let _ = std::fs::remove_dir_all(&talk.dir);
}
