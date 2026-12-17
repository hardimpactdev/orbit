//! Binary `conn-proto` v3 wire helpers (`orchestrationProtocol=3` on `/ws` and QUIC).

use conn_contract::{
    ORCHESTRATION_PROTOCOL_QUERY_PARAM, OrchestrationV2ThreadStreamItem,
    OrchestrationV2ThreadStreamItemLivePreview,
};
use conn_proto::{
    ClientFrame, LiveFrame, MAX_WIRE_FRAME_BYTES, ORCHESTRATION_PROTOCOL_V3, RpcCause, RpcExit,
    RpcRequest, ServerFrame, StreamChunkItem, WireRequestId, decode_frame_with_limit, encode_frame,
};
use conn_ws::{CauseReason, Exit, FromClient, FromServer, RequestId};
use serde_json::{Value, value::RawValue};
use url::Url;

use crate::ClientError;
use crate::wire::IncomingServerFrame;

/// Environment variable overriding binary WS v3 opt-in (`CONN_PROTO_V3=1` / `0`).
pub(crate) const PROTO_V3_ENV: &str = "CONN_PROTO_V3";

/// Reads the optional `CONN_PROTO_V3` override from the process environment.
pub(crate) fn proto_v3_env_override() -> Option<bool> {
    let raw = std::env::var(PROTO_V3_ENV).ok()?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// Builds `ws(s)://host:port/ws?orchestrationProtocol=3` from an HTTP(S) base URL.
/// Binary WS v3 uses `conn-proto` (`postcard` + `lz4_flex` > 4 KiB) with no `frameParts`.
pub(crate) fn build_ws_v3_url(http_base_url: &Url) -> Result<Url, ClientError> {
    let mut ws_url = http_base_url.join("ws")?;
    let ws_scheme = match ws_url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        other => {
            return Err(ClientError::Connection(format!(
                "unsupported server url scheme: {other}"
            )));
        }
    };
    ws_url
        .set_scheme(ws_scheme)
        .map_err(|()| ClientError::Connection(format!("failed to set scheme {ws_scheme}")))?;
    ws_url.query_pairs_mut().clear().append_pair(
        ORCHESTRATION_PROTOCOL_QUERY_PARAM,
        ORCHESTRATION_PROTOCOL_V3,
    );
    Ok(ws_url)
}

pub(crate) fn ws_id_to_wire(id: &RequestId) -> WireRequestId {
    match id {
        RequestId::Number(n) => WireRequestId::Number(*n),
        RequestId::String(s) => WireRequestId::String(s.clone()),
    }
}

pub(crate) fn wire_id_to_ws(id: WireRequestId) -> RequestId {
    match id {
        WireRequestId::Number(n) => RequestId::Number(n),
        WireRequestId::String(s) => RequestId::String(s),
    }
}

/// Converts a `conn-ws` [`FromClient`] frame into a `conn-proto` [`ClientFrame`].
pub(crate) fn from_client_to_v3(frame: &FromClient) -> Result<ClientFrame, serde_json::Error> {
    match frame {
        FromClient::Request(req) => Ok(ClientFrame::Request(RpcRequest {
            id: ws_id_to_wire(&req.id),
            tag: req.tag.clone(),
            payload_json: serde_json::to_vec(&req.payload)?,
            headers: req.headers.clone(),
            is_notification: req.is_notification.unwrap_or(false),
            discard: req.discard.unwrap_or(false),
        })),
        FromClient::Ack { request_id } => Ok(ClientFrame::Ack {
            request_id: ws_id_to_wire(request_id),
        }),
        FromClient::Interrupt { request_id } => Ok(ClientFrame::Interrupt {
            request_id: ws_id_to_wire(request_id),
        }),
        FromClient::Ping => Ok(ClientFrame::Ping { nonce: 0 }),
        FromClient::Eof => Ok(ClientFrame::Eof),
    }
}

/// Encodes a [`FromClient`] frame as a `conn-proto` binary payload (`postcard` + `lz4_flex` > 4 KiB).
pub(crate) fn encode_client_frame_v3(frame: &FromClient) -> Result<Vec<u8>, String> {
    let v3 = from_client_to_v3(frame)
        .map_err(|err| format!("failed to convert client frame to v3: {err}"))?;
    encode_frame(&v3).map_err(|err| format!("failed to encode v3 client frame: {err}"))
}

/// Converts a native binary [`LiveFrame`] directly into an [`OrchestrationV2ThreadStreamItem`]
/// without JSON parsing on the `Append` / `Clear` hot path.
pub(crate) fn live_frame_to_thread_item(
    frame: LiveFrame,
) -> Option<OrchestrationV2ThreadStreamItem> {
    match frame {
        LiveFrame::Append {
            item_id,
            run_id,
            kind,
            epoch,
            offset,
            delta,
            ..
        } => Some(OrchestrationV2ThreadStreamItem::LivePreview(
            OrchestrationV2ThreadStreamItemLivePreview {
                kind: conn_contract::lit::LivePreview,
                action: "append".to_owned(),
                item_id,
                run_id,
                item_type: Some(kind.as_item_type().to_owned()),
                epoch,
                ordinal: None,
                offset: Some(offset),
                delta: Some(delta),
                text: None,
                item: None,
            },
        )),
        LiveFrame::Replace {
            item_id,
            run_id,
            kind,
            ordinal,
            epoch,
            text,
            item_shell_json,
            ..
        } => {
            let item = item_shell_json
                .as_deref()
                .and_then(|bytes| serde_json::from_slice(bytes).ok());
            Some(OrchestrationV2ThreadStreamItem::LivePreview(
                OrchestrationV2ThreadStreamItemLivePreview {
                    kind: conn_contract::lit::LivePreview,
                    action: "replace".to_owned(),
                    item_id,
                    run_id,
                    item_type: Some(kind.as_item_type().to_owned()),
                    epoch,
                    ordinal,
                    offset: None,
                    delta: None,
                    text: Some(text),
                    item,
                },
            ))
        }
        LiveFrame::Clear { item_id, epoch, .. } => item_id.map(|id| {
            OrchestrationV2ThreadStreamItem::LivePreview(
                OrchestrationV2ThreadStreamItemLivePreview {
                    kind: conn_contract::lit::LivePreview,
                    action: "clear".to_owned(),
                    item_id: id,
                    run_id: None,
                    item_type: None,
                    epoch,
                    ordinal: None,
                    offset: None,
                    delta: None,
                    text: None,
                    item: None,
                },
            )
        }),
        LiveFrame::Begin {
            item_id,
            run_id,
            kind,
            ordinal,
            epoch,
            ..
        } => Some(OrchestrationV2ThreadStreamItem::LivePreview(
            OrchestrationV2ThreadStreamItemLivePreview {
                kind: conn_contract::lit::LivePreview,
                action: "replace".to_owned(),
                item_id,
                run_id,
                item_type: Some(kind.as_item_type().to_owned()),
                epoch,
                ordinal,
                offset: None,
                delta: None,
                text: Some(String::new()),
                item: None,
            },
        )),
        LiveFrame::TurnSettled { .. } | LiveFrame::ThreadInvalidated { .. } => None,
    }
}

fn rpc_exit_to_ws(exit: RpcExit) -> Exit {
    match exit {
        RpcExit::Success { value_json } => {
            let value = if value_json.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&value_json).unwrap_or(Value::Null)
            };
            Exit::Success { value }
        }
        RpcExit::Failure { cause } => Exit::Failure {
            cause: cause
                .into_iter()
                .map(|c| match c {
                    RpcCause::Fail { error_json } => CauseReason::Fail {
                        error: serde_json::from_slice(&error_json).unwrap_or(Value::Null),
                    },
                    RpcCause::Die { defect_json } => CauseReason::Die {
                        defect: serde_json::from_slice(&defect_json).unwrap_or(Value::Null),
                    },
                    RpcCause::Interrupt { fiber_id } => CauseReason::Interrupt { fiber_id },
                })
                .collect(),
        },
    }
}

/// Decodes one `conn-proto` binary [`ServerFrame`] into the driver's [`IncomingServerFrame`].
pub(crate) fn decode_server_frame_v3(bytes: &[u8]) -> Result<IncomingServerFrame, String> {
    let frame: ServerFrame = decode_frame_with_limit(bytes, MAX_WIRE_FRAME_BYTES)
        .map_err(|err| format!("v3 decode error: {err}"))?;
    Ok(server_frame_to_incoming(frame))
}

/// Converts a decoded [`ServerFrame`] into [`IncomingServerFrame`].
pub(crate) fn server_frame_to_incoming(frame: ServerFrame) -> IncomingServerFrame {
    match frame {
        ServerFrame::Live { request_id, frame } => {
            let request_id = wire_id_to_ws(request_id);
            match live_frame_to_thread_item(frame) {
                Some(item) => IncomingServerFrame::Live { request_id, item },
                None => IncomingServerFrame::V3Chunk {
                    request_id,
                    items: Vec::new(),
                },
            }
        }
        ServerFrame::Chunk { request_id, items } => {
            let request_id = wire_id_to_ws(request_id);
            let all_json = items
                .iter()
                .all(|item| matches!(item, StreamChunkItem::JsonBytes(_)));
            if all_json {
                let mut raw_values = Vec::with_capacity(items.len());
                for item in items {
                    if let StreamChunkItem::JsonBytes(bytes) = item
                        && let Ok(text) = String::from_utf8(bytes)
                        && let Ok(raw) = RawValue::from_string(text)
                    {
                        raw_values.push(raw);
                    }
                }
                IncomingServerFrame::Chunk {
                    request_id,
                    values: raw_values,
                }
            } else {
                IncomingServerFrame::V3Chunk { request_id, items }
            }
        }
        ServerFrame::Exit { request_id, exit } => IncomingServerFrame::Other(FromServer::Exit {
            request_id: wire_id_to_ws(request_id),
            exit: rpc_exit_to_ws(exit),
        }),
        ServerFrame::Pong { .. } => IncomingServerFrame::Other(FromServer::Pong),
        ServerFrame::Defect { defect_json } => IncomingServerFrame::Other(FromServer::Defect {
            defect: serde_json::from_slice(&defect_json).unwrap_or(Value::Null),
        }),
        ServerFrame::Snapshot {
            request_id,
            snapshot,
        } => IncomingServerFrame::V3Chunk {
            request_id: wire_id_to_ws(request_id),
            items: vec![StreamChunkItem::Snapshot(snapshot)],
        },
        ServerFrame::TurnBatch { request_id, batch } => IncomingServerFrame::V3Chunk {
            request_id: wire_id_to_ws(request_id),
            items: vec![StreamChunkItem::Turns(batch)],
        },
        ServerFrame::SyncCatchup {
            request_id,
            thread_id,
            next_turn_idx,
            settled_turns,
            live_snapshot,
        } => {
            let mut items = Vec::with_capacity(1 + live_snapshot.len());
            if !settled_turns.is_empty() {
                items.push(StreamChunkItem::Turns(conn_proto::TurnBatch {
                    thread_id,
                    sequence: i64::try_from(next_turn_idx).unwrap_or(i64::MAX),
                    turns: settled_turns,
                    has_more: false,
                }));
            }
            for live in live_snapshot {
                items.push(StreamChunkItem::Live(live));
            }
            IncomingServerFrame::V3Chunk {
                request_id: wire_id_to_ws(request_id),
                items,
            }
        }
        ServerFrame::AuthOk { .. } | ServerFrame::AuthErr { .. } | ServerFrame::BulkAck { .. } => {
            IncomingServerFrame::Other(FromServer::Pong)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_proto::TurnItemKind;

    #[test]
    fn builds_ws_v3_url_without_frame_parts() {
        let http = Url::parse("http://127.0.0.1:3773").expect("valid url");
        assert_eq!(
            build_ws_v3_url(&http).expect("ws v3 url").as_str(),
            "ws://127.0.0.1:3773/ws?orchestrationProtocol=3",
            "http base url must map to ws with orchestrationProtocol=3 and no frameParts"
        );
        let https = Url::parse("https://conn.example.com/sub/").expect("valid url");
        assert_eq!(
            build_ws_v3_url(&https).expect("wss v3 url").as_str(),
            "wss://conn.example.com/sub/ws?orchestrationProtocol=3",
            "https base url with subpath must map to wss with orchestrationProtocol=3"
        );
    }

    #[test]
    fn live_frame_append_converts_without_json_parsing() {
        let frame = ServerFrame::Live {
            request_id: WireRequestId::Number(9),
            frame: LiveFrame::Append {
                thread_id: "t1".to_owned(),
                item_id: "item-1".to_owned(),
                run_id: Some("run-1".to_owned()),
                kind: TurnItemKind::AssistantMessage,
                epoch: 2,
                offset: 10,
                delta: "world".to_owned(),
            },
        };
        let wire = encode_frame(&frame).expect("encode live frame");
        let incoming = decode_server_frame_v3(&wire).expect("decode live frame");
        let IncomingServerFrame::Live {
            request_id,
            item: OrchestrationV2ThreadStreamItem::LivePreview(lp),
        } = incoming
        else {
            panic!("expected IncomingServerFrame::Live");
        };
        assert_eq!(request_id, RequestId::Number(9), "request_id mismatch");
        assert_eq!(lp.action, "append", "action mismatch");
        assert_eq!(lp.item_id, "item-1", "item_id mismatch");
        assert_eq!(lp.epoch, 2, "epoch mismatch");
        assert_eq!(lp.offset, Some(10), "offset mismatch");
        assert_eq!(lp.delta.as_deref(), Some("world"), "delta mismatch");
    }
}
