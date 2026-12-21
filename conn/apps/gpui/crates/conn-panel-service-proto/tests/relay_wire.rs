//! The relays' messages on the wire: large bodies stay unescaped and every frame stays under the
//! transport limit.

#![expect(clippy::expect_used, reason = "test assertions panic")]

use conn_panel_service_proto::{
    ApiResponse, BodyEncoding, BridgeSessionId, Chunker, ForwardKind, ForwardedRequestId,
    MAX_FRAME_BYTES, Reassembler, ServiceToShell, ShellToService,
};

fn roundtrip<T: serde::Serialize + serde::de::DeserializeOwned>(
    message: &T,
    body: &[u8],
) -> (T, Vec<u8>, usize) {
    let frames: Vec<Vec<u8>> = Chunker::new()
        .encode(message, body)
        .expect("encode")
        .collect();
    let mut reassembler = Reassembler::new();
    let mut whole = None;
    for frame in &frames {
        assert!(
            frame.len() < MAX_FRAME_BYTES,
            "a frame of {} bytes",
            frame.len()
        );
        whole = reassembler.push(frame).expect("push");
    }
    let message = whole.expect("whole");
    (
        message.decode().expect("decode"),
        message.body,
        frames.len(),
    )
}

#[test]
fn a_20_mib_lossy_response_travels_raw_beside_its_metadata() {
    // 20 MiB of text full of control characters and replacement characters: escaped as JSON it
    // would grow several-fold.
    let raw: Vec<u8> = (0..20 * 1024 * 1024)
        .map(|i: usize| [0x00, 0xff, 0x1f, b'"', b'\\', 0x07][i % 6])
        .collect();
    let body = String::from_utf8_lossy(&raw).into_owned();
    let mut message = ServiceToShell::ApiResponseObserved {
        session_id: BridgeSessionId(3),
        method: "GET".into(),
        url: "http://127.0.0.1:1/x".into(),
        response: ApiResponse {
            error: None,
            status: 200,
            status_text: "OK".into(),
            url: "http://127.0.0.1:1/x".into(),
            headers: Vec::new(),
            body: body.clone(),
            body_encoding: BodyEncoding::Text,
            size: raw.len() as u64,
            truncated: false,
            duration_ms: 1.5,
        },
    };
    let taken = message.take_body();
    assert_eq!(taken.len(), body.len(), "the whole body is taken");
    let (mut decoded, wire_body, frames) = roundtrip(&message, &taken);
    assert!(frames <= 48, "within the 96 MiB cap: {frames} frames");
    decoded.put_body(wire_body);
    match decoded {
        ServiceToShell::ApiResponseObserved { response, .. } => {
            assert_eq!(response.body, body, "byte for byte");
            assert_eq!(response.status, 200, "metadata");
        }
        other => panic!("decoded {other:?}"),
    }
}

#[test]
fn a_4_mib_rpc_payload_fits_the_chunked_codec() {
    let payload = serde_json::json!({ "blob": "a".repeat(4 * 1024 * 1024) });
    let message = ServiceToShell::ForwardRequest {
        forward_id: ForwardedRequestId(1),
        session_id: BridgeSessionId(1),
        upstream_key: Some("u".into()),
        context_key: None,
        request: ForwardKind::Rpc {
            method: "pullRequests.list".into(),
            payload: payload.clone(),
        },
    };
    let (decoded, _, frames) = roundtrip(&message, &[]);
    assert!(frames >= 3, "split: {frames}");
    assert_eq!(decoded, message, "intact");
    let reply = ShellToService::ForwardReply {
        forward_id: ForwardedRequestId(1),
        outcome: conn_panel_service_proto::ForwardOutcome::Ok { result: payload },
    };
    assert_eq!(roundtrip(&reply, &[]).0, reply, "and back");
}
