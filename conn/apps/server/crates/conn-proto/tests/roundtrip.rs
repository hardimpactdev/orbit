use conn_proto::{
    COMPRESSION_THRESHOLD_BYTES, ClientFrame, FLAG_LZ4, FLAG_RAW, LiveFrame, ProtoError,
    QuicEndpointInfo, RpcCause, RpcExit, RpcRequest, ServerFrame, StreamChunkItem, StreamLane,
    ThreadSnapshot, TransportKind, Turn, TurnBatch, TurnItem, TurnItemKind, TurnItemStatus,
    TurnStatus, WireRequestId, decode_frame, decode_frame_with_limit, encode_frame,
    encode_length_prefixed, parse_length_prefix,
};

#[test]
fn small_live_frame_uses_raw_flag_and_roundtrips() {
    let frame = ServerFrame::Live {
        request_id: WireRequestId::Number(7),
        frame: LiveFrame::Append {
            thread_id: "t-1".to_owned(),
            item_id: "item-1".to_owned(),
            run_id: Some("run-1".to_owned()),
            kind: TurnItemKind::AssistantMessage,
            epoch: 3,
            offset: 42,
            delta: "Hello, world!".to_owned(),
        },
    };
    let wire = encode_frame(&frame).expect("small LiveFrame encodes");
    assert_eq!(
        wire[0], FLAG_RAW,
        "frames <= 4 KiB must use raw postcard encoding"
    );
    assert!(
        wire.len() < 80,
        "small LiveFrame::Append must be compact, got {} bytes",
        wire.len()
    );
    let decoded: ServerFrame = decode_frame(&wire).expect("small LiveFrame decodes");
    assert_eq!(decoded, frame, "LiveFrame roundtrip must be byte-identical");
}

#[test]
fn large_snapshot_compresses_with_lz4_and_roundtrips() {
    let mut turns = Vec::with_capacity(60);
    for idx in 0..60u64 {
        turns.push(Turn {
            turn_idx: idx,
            turn_id: format!("turn-{idx}"),
            thread_id: "thread-large".to_owned(),
            status: TurnStatus::Completed,
            created_at_ms: 1_700_000_000_000 + (idx as i64) * 1000,
            completed_at_ms: Some(1_700_000_000_500 + (idx as i64) * 1000),
            items: vec![
                TurnItem {
                    id: format!("u-{idx}"),
                    turn_id: Some(format!("turn-{idx}")),
                    run_id: None,
                    ordinal: Some(0),
                    kind: TurnItemKind::UserMessage,
                    status: TurnItemStatus::Completed,
                    text: format!("User prompt {idx}: explain async Rust futures."),
                    created_at_ms: 1_700_000_000_000,
                    updated_at_ms: 1_700_000_000_000,
                    metadata_json: None,
                },
                TurnItem {
                    id: format!("a-{idx}"),
                    turn_id: Some(format!("turn-{idx}")),
                    run_id: Some(format!("run-{idx}")),
                    ordinal: Some(1),
                    kind: TurnItemKind::AssistantMessage,
                    status: TurnItemStatus::Completed,
                    text: "fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> { Poll::Ready(()) }\n"
                        .repeat(12),
                    created_at_ms: 1_700_000_000_100,
                    updated_at_ms: 1_700_000_000_500,
                    metadata_json: None,
                },
            ],
        });
    }
    let frame = ServerFrame::Snapshot {
        request_id: WireRequestId::Number(1),
        snapshot: ThreadSnapshot {
            thread_id: "thread-large".to_owned(),
            snapshot_sequence: 120,
            total_turns: 60,
            has_more_history: false,
            turns,
        },
    };
    let raw_postcard = postcard::to_allocvec(&frame).expect("raw postcard encodes");
    assert!(
        raw_postcard.len() > COMPRESSION_THRESHOLD_BYTES,
        "test snapshot must exceed 4 KiB threshold"
    );
    let wire = encode_frame(&frame).expect("large snapshot encodes");
    assert_eq!(
        wire[0], FLAG_LZ4,
        "compressible frames > 4 KiB must use FLAG_LZ4"
    );
    assert!(
        wire.len() * 3 < raw_postcard.len(),
        "lz4 should substantially compress repetitive code snapshot ({} vs {})",
        wire.len(),
        raw_postcard.len()
    );
    let decoded: ServerFrame = decode_frame(&wire).expect("compressed snapshot decodes");
    assert_eq!(decoded, frame, "compressed snapshot roundtrip must match");
}

#[test]
fn rejects_decompression_bomb_before_allocation() {
    // Fabricate a header claiming 500 MiB uncompressed payload.
    let mut forged = vec![FLAG_LZ4];
    forged.extend_from_slice(&(500u32 * 1024 * 1024).to_le_bytes());
    forged.extend_from_slice(&[0u8; 8]);
    let err = decode_frame_with_limit::<ServerFrame>(&forged, 1024 * 1024)
        .expect_err("oversized declared lz4 length must be rejected");
    assert!(
        matches!(
            err,
            ProtoError::FrameTooLarge {
                actual: 524_288_000,
                limit: 1_048_576
            }
        ),
        "unexpected error variant: {err:?}"
    );
}

#[test]
fn rejects_empty_and_unknown_flag_frames() {
    assert!(
        matches!(
            decode_frame::<ClientFrame>(&[]),
            Err(ProtoError::EmptyFrame)
        ),
        "empty slice must fail with EmptyFrame"
    );
    assert!(
        matches!(
            decode_frame::<ClientFrame>(&[0x7f, 1, 2]),
            Err(ProtoError::UnknownFlag(0x7f))
        ),
        "unknown flag byte must fail with UnknownFlag"
    );
}

#[test]
fn roundtrips_all_client_and_server_frame_variants_and_lane_routing() {
    let client_frames = [
        (
            ClientFrame::Auth {
                bearer_token: "tok".to_owned(),
                protocol_version: 3,
            },
            StreamLane::Urgent,
        ),
        (
            ClientFrame::Request(RpcRequest {
                id: WireRequestId::Number(1),
                tag: "orchestration.dispatchCommand".to_owned(),
                payload_json: br#"{"type":"thread.turn.stop"}"#.to_vec(),
                headers: vec![("x-test".to_owned(), "1".to_owned())],
                is_notification: false,
                discard: false,
            }),
            StreamLane::Urgent,
        ),
        (
            ClientFrame::Request(RpcRequest {
                id: WireRequestId::String("diff-1".to_owned()),
                tag: "orchestration.getFullThreadDiff".to_owned(),
                payload_json: br#"{"threadId":"t1"}"#.to_vec(),
                headers: Vec::new(),
                is_notification: false,
                discard: false,
            }),
            StreamLane::Bulk,
        ),
        (
            ClientFrame::Ack {
                request_id: WireRequestId::Number(1),
            },
            StreamLane::Urgent,
        ),
        (
            ClientFrame::Interrupt {
                request_id: WireRequestId::Number(1),
            },
            StreamLane::Urgent,
        ),
        (
            ClientFrame::FetchTurns {
                request_id: WireRequestId::Number(2),
                thread_id: "t1".to_owned(),
                before_turn_idx: Some(10),
                limit: 20,
            },
            StreamLane::Bulk,
        ),
        (
            ClientFrame::BulkPayload {
                request_id: WireRequestId::Number(3),
                data: vec![0xAB; 64],
            },
            StreamLane::Bulk,
        ),
        (ClientFrame::Ping { nonce: 99 }, StreamLane::Urgent),
        (ClientFrame::Eof, StreamLane::Urgent),
    ];

    for (frame, expected_lane) in client_frames {
        assert_eq!(
            StreamLane::for_client_frame(&frame),
            expected_lane,
            "client lane routing mismatch for {frame:?}"
        );
        let framed = encode_length_prefixed(&frame, 1024 * 1024).expect("length-prefixed encode");
        let len = parse_length_prefix(framed[..4].try_into().expect("4-byte header"), 1024 * 1024)
            .expect("parse header");
        assert_eq!(len, framed.len() - 4, "prefix must match payload bytes");
        let decoded: ClientFrame = decode_frame(&framed[4..]).expect("decode client frame");
        assert_eq!(decoded, frame, "client frame roundtrip mismatch");
    }

    let server_frames = [
        (
            ServerFrame::AuthOk {
                protocol_version: 3,
                environment_id: "env-1".to_owned(),
            },
            StreamLane::Urgent,
        ),
        (
            ServerFrame::Live {
                request_id: WireRequestId::Number(1),
                frame: LiveFrame::Begin {
                    thread_id: "t1".to_owned(),
                    item_id: "i1".to_owned(),
                    run_id: None,
                    kind: TurnItemKind::Reasoning,
                    ordinal: Some(0),
                    epoch: 1,
                    created_at_ms: 100,
                },
            },
            StreamLane::Realtime,
        ),
        (
            ServerFrame::TurnBatch {
                request_id: WireRequestId::Number(2),
                batch: TurnBatch {
                    thread_id: "t1".to_owned(),
                    sequence: 5,
                    turns: Vec::new(),
                    has_more: false,
                },
            },
            StreamLane::Bulk,
        ),
        (
            ServerFrame::SyncCatchup {
                request_id: WireRequestId::Number(22),
                thread_id: "t1".to_owned(),
                next_turn_idx: 3,
                settled_turns: Vec::new(),
                live_snapshot: vec![LiveFrame::Replace {
                    thread_id: "t1".to_owned(),
                    item_id: "item-live".to_owned(),
                    run_id: Some("run-3".to_owned()),
                    kind: TurnItemKind::AssistantMessage,
                    ordinal: Some(1),
                    epoch: 4,
                    text: "partial stream".to_owned(),
                    item_shell_json: None,
                }],
            },
            StreamLane::Realtime,
        ),
        (
            ServerFrame::Chunk {
                request_id: WireRequestId::Number(3),
                items: vec![StreamChunkItem::Live(LiveFrame::Clear {
                    thread_id: "t1".to_owned(),
                    item_id: Some("i1".to_owned()),
                    epoch: 1,
                })],
            },
            StreamLane::Realtime,
        ),
        (
            ServerFrame::Exit {
                request_id: WireRequestId::Number(4),
                exit: RpcExit::Failure {
                    cause: vec![RpcCause::Fail {
                        error_json: br#"{"_tag":"Err"}"#.to_vec(),
                    }],
                },
            },
            StreamLane::Urgent,
        ),
        (
            ServerFrame::BulkAck {
                request_id: WireRequestId::Number(5),
                received_bytes: 1024 * 1024,
            },
            StreamLane::Bulk,
        ),
        (ServerFrame::Pong { nonce: 99 }, StreamLane::Urgent),
    ];

    for (frame, expected_lane) in server_frames {
        assert_eq!(
            StreamLane::for_server_frame(&frame),
            expected_lane,
            "server lane routing mismatch for {frame:?}"
        );
        let wire = encode_frame(&frame).expect("encode server frame");
        let decoded: ServerFrame = decode_frame(&wire).expect("decode server frame");
        assert_eq!(decoded, frame, "server frame roundtrip mismatch");
    }

    assert!(
        StreamLane::Urgent.quic_priority() > StreamLane::Realtime.quic_priority()
            && StreamLane::Realtime.quic_priority() > StreamLane::Bulk.quic_priority(),
        "QUIC stream priority order must be Urgent > Realtime > Bulk"
    );
    assert_eq!(
        TransportKind::WebSocketBinaryV3.as_str(),
        "ws-v3-binary",
        "transport label must match"
    );
    let quic_info = QuicEndpointInfo {
        port: 3773,
        cert_sha256: "a".repeat(64),
        alpn: "conn-v3".to_owned(),
    };
    let wire = encode_frame(&quic_info).expect("quic info encodes");
    let decoded: QuicEndpointInfo = decode_frame(&wire).expect("quic info decodes");
    assert_eq!(decoded, quic_info, "QuicEndpointInfo roundtrip mismatch");

    // Ordered frames (Chunk + Exit) of a single RPC must stay pinned to one lane regardless of
    // payload size so small Exit/Chunk frames can never overtake large Chunks on QUIC.
    let large_chunk = ServerFrame::Chunk {
        request_id: WireRequestId::Number(10),
        items: vec![StreamChunkItem::JsonBytes(vec![b'x'; 16 * 1024])],
    };
    let small_chunk = ServerFrame::Chunk {
        request_id: WireRequestId::Number(10),
        items: vec![StreamChunkItem::JsonBytes(br#"{"seq":2}"#.to_vec())],
    };
    let small_exit = ServerFrame::Exit {
        request_id: WireRequestId::Number(10),
        exit: RpcExit::success(b"null".to_vec()),
    };
    for rpc_lane in [StreamLane::Urgent, StreamLane::Bulk] {
        assert_eq!(
            StreamLane::for_server_frame_in_rpc(&large_chunk, rpc_lane),
            rpc_lane
        );
        assert_eq!(
            StreamLane::for_server_frame_in_rpc(&small_chunk, rpc_lane),
            rpc_lane
        );
        assert_eq!(
            StreamLane::for_server_frame_in_rpc(&small_exit, rpc_lane),
            rpc_lane
        );
    }
}
