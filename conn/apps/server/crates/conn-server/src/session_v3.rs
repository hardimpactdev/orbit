//! Binary `conn-proto` v3 session loop (`orchestrationProtocol=3` on `/ws` and QUIC `quinn`).
//!
//! Runs the same [`MethodTable`] handlers, [`SessionGate`] checks, and [`ack_window::Window`]
//! stream backpressure as JSON WS v2 (`session.rs`), while encoding every wire frame with
//! `conn-proto` (`postcard` + transparent `lz4_flex` > 4 KiB) and emitting live preview deltas
//! as native binary [`LiveFrame`] messages without JSON overhead.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    sync::Arc,
    time::Duration,
};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use conn_proto::{
    ClientFrame, LiveFrame, MAX_WIRE_FRAME_BYTES, RpcCause, RpcExit, RpcRequest, ServerFrame,
    StreamChunkItem, StreamLane, ThreadSnapshot, Turn, TurnItem, TurnItemKind, TurnItemStatus,
    TurnStatus, WireRequestId, decode_frame_with_limit, encode_frame,
};
use conn_ws::{ack_window, ack_window::Window, error_defect};
use serde_json::Value;
use tokio::{sync::mpsc, task::AbortHandle};

use crate::{
    session::{
        CLOSE_NORMAL, CLOSE_POLICY, CLOSE_SERVICE_RESTART, CLOSE_SERVICE_RESTART_REASON,
        CLOSE_TOO_LARGE, RESTART_CLOSE_TIMEOUT, SessionGate, SessionOptions, pass, wait_shutdown,
    },
    table::{CallContext, Failure, Handler, ItemStream, MethodTable},
};

/// Environment toggle for binary WS v3 (`CONN_PROTO_V3=0` disables `/ws?orchestrationProtocol=3`).
pub const PROTO_V3_ENV: &str = "CONN_PROTO_V3";

/// Frames waiting for the transport, across all calls of one connection.
const OUTBOX: usize = 32;
/// Most values sent in one `Chunk`.
const MAX_CHUNK_VALUES: usize = 64;

/// Whether binary WS v3 (`orchestrationProtocol=3`) is enabled on this server.
/// Enabled by default (opt-in per client via `orchestrationProtocol=3`); set `CONN_PROTO_V3=0`
/// to force v2-only mode for A/B benchmarks or rollback.
pub fn enabled() -> bool {
    match std::env::var(PROTO_V3_ENV) {
        Ok(val) => !matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

/// WebSocket options for binary WS v3: disables `permessage-deflate` so `conn-proto`'s
/// `lz4_flex` compression (> 4 KiB) handles compression directly without double-compressing.
pub fn binary_ws_options(max_message_bytes: usize) -> yawc::Options {
    yawc::Options::default()
        .with_max_payload_read(max_message_bytes)
        .with_compression_level(yawc::CompressionLevel::none())
}

/// What a binary v3 session reads from its underlying transport (WS v3 or QUIC).
#[derive(Debug)]
pub enum BinaryIncoming {
    /// One complete encoded `conn-proto` frame.
    Frame(Vec<u8>),
    /// A message exceeded the configured frame limit.
    TooLarge,
    /// The peer closed the transport.
    Closed,
}

/// Binary framed transport for [`run`]: implemented by WS v3 sockets and QUIC 3-stream sessions.
pub trait V3Transport: Send {
    fn recv(&mut self) -> impl Future<Output = BinaryIncoming> + Send;
    /// Sends one `conn-proto`-encoded frame on `lane`. Returns `false` once the peer is gone.
    fn send(&mut self, lane: StreamLane, bytes: Vec<u8>) -> impl Future<Output = bool> + Send;
    fn close(&mut self, code: u16, reason: &'static str) -> impl Future<Output = ()> + Send;
}

impl V3Transport for yawc::HttpWebSocket {
    async fn recv(&mut self) -> BinaryIncoming {
        loop {
            return match self.next_frame().await {
                Ok(frame) => match frame.opcode() {
                    yawc::OpCode::Binary => BinaryIncoming::Frame(frame.into_payload().into()),
                    yawc::OpCode::Close => BinaryIncoming::Closed,
                    // yawc answers pings itself; ignore stray text frames on binary v3.
                    _ => continue,
                },
                Err(yawc::WebSocketError::FrameTooLarge) => BinaryIncoming::TooLarge,
                Err(_) => BinaryIncoming::Closed,
            };
        }
    }

    async fn send(&mut self, _lane: StreamLane, bytes: Vec<u8>) -> bool {
        futures_util::SinkExt::send(self, yawc::Frame::binary(bytes))
            .await
            .is_ok()
    }

    async fn close(&mut self, code: u16, reason: &'static str) {
        let frame = yawc::Frame::close(code.into(), reason);
        let _ = futures_util::SinkExt::send(self, frame).await;
    }
}

impl V3Transport for WebSocket {
    async fn recv(&mut self) -> BinaryIncoming {
        loop {
            return match WebSocket::recv(self).await {
                Some(Ok(Message::Binary(bytes))) => BinaryIncoming::Frame(bytes.to_vec()),
                Some(Ok(Message::Text(_) | Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_))) | None => BinaryIncoming::Closed,
                Some(Err(error)) if error.to_string().contains("too long") => {
                    BinaryIncoming::TooLarge
                }
                Some(Err(_)) => BinaryIncoming::Closed,
            };
        }
    }

    async fn send(&mut self, _lane: StreamLane, bytes: Vec<u8>) -> bool {
        WebSocket::send(self, Message::Binary(bytes.into()))
            .await
            .is_ok()
    }

    async fn close(&mut self, code: u16, reason: &'static str) {
        let frame = CloseFrame {
            code,
            reason: reason.into(),
        };
        let _ = WebSocket::send(self, Message::Close(Some(frame))).await;
    }
}

#[derive(Debug)]
enum Out {
    Frame {
        id: WireRequestId,
        lane: StreamLane,
        bytes: Vec<u8>,
    },
    Exit {
        id: WireRequestId,
        lane: StreamLane,
        bytes: Vec<u8>,
    },
    Done {
        id: WireRequestId,
    },
}

struct Call {
    task: AbortHandle,
    acks: Option<mpsc::Sender<()>>,
    lane: StreamLane,
    silent: bool,
}

#[derive(Default)]
struct Calls(HashMap<WireRequestId, Call>);

impl Drop for Calls {
    fn drop(&mut self) {
        for call in self.0.values() {
            call.task.abort();
        }
    }
}

async fn write_gated<T: V3Transport>(
    socket: &mut T,
    lane: StreamLane,
    bytes: Vec<u8>,
    gate: Option<&SessionGate>,
) -> bool {
    let Some(gate) = gate else {
        return socket.send(lane, bytes).await;
    };
    if !pass(Some(gate)).await {
        return false;
    }
    let closed = gate.0.closed();
    tokio::select! {
        biased;
        () = closed => false,
        sent = socket.send(lane, bytes) => sent,
    }
}

async fn end<T: V3Transport>(
    socket: &mut T,
    code: u16,
    reason: &'static str,
    gate: Option<&SessionGate>,
) {
    let Some(gate) = gate else {
        socket.close(code, reason).await;
        return;
    };
    let closed = gate.0.closed();
    tokio::select! {
        biased;
        () = closed => {}
        _ = tokio::time::timeout(Duration::from_millis(100), socket.close(code, reason)) => {}
    }
}

async fn revoke<T: V3Transport>(socket: &mut T) {
    let _ = tokio::time::timeout(
        Duration::from_millis(100),
        socket.close(CLOSE_POLICY, "access revoked"),
    )
    .await;
}

async fn restart_close<T: V3Transport>(socket: &mut T) {
    let _ = tokio::time::timeout(
        RESTART_CLOSE_TIMEOUT,
        socket.close(CLOSE_SERVICE_RESTART, CLOSE_SERVICE_RESTART_REASON),
    )
    .await;
}

/// Runs one binary `conn-proto` v3 session until the peer disconnects, sends `Eof`, or its
/// managed gate closes.
pub async fn run<T: V3Transport>(mut socket: T, table: Arc<MethodTable>, options: SessionOptions) {
    let context = CallContext {
        connection_id: crate::session::next_connection_id(),
        ..options.context.clone()
    };
    struct Disconnect(Arc<MethodTable>, u64);
    impl Drop for Disconnect {
        fn drop(&mut self) {
            self.0.disconnect(self.1);
        }
    }
    let _disconnect = Disconnect(table.clone(), context.connection_id);
    let (outbox, mut out) = mpsc::channel::<Out>(OUTBOX);
    let mut calls = Calls::default();
    let mut ended = false;
    let gate = options.gate.clone();
    let mut shutdown = options.shutdown.clone();
    let engine = options.engine.clone();
    let turn_hub = options.turn_hub.clone();
    let max_decode = options.max_message_bytes.min(MAX_WIRE_FRAME_BYTES);
    let gate_closed = match &gate {
        Some(gate) => gate.0.closed(),
        None => Box::pin(std::future::pending()),
    };
    tokio::pin!(gate_closed);

    loop {
        if shutdown.as_ref().is_some_and(|rx| *rx.borrow()) {
            restart_close(&mut socket).await;
            return;
        }
        if !pass(gate.as_ref()).await {
            revoke(&mut socket).await;
            return;
        }
        if ended && calls.0.is_empty() {
            end(&mut socket, CLOSE_NORMAL, "", gate.as_ref()).await;
            return;
        }
        tokio::select! {
            () = wait_shutdown(&mut shutdown) => {
                restart_close(&mut socket).await;
                return;
            }
            Some(frame) = out.recv() => {
                let (lane, bytes) = match frame {
                    Out::Frame { id, lane, bytes } if calls.0.contains_key(&id) => (lane, bytes),
                    Out::Exit { id, lane, bytes } if calls.0.remove(&id).is_some() => (lane, bytes),
                    Out::Done { id } => {
                        calls.0.remove(&id);
                        continue;
                    }
                    _ => continue,
                };
                if !write_gated(&mut socket, lane, bytes, gate.as_ref()).await {
                    return;
                }
            }
            incoming = socket.recv() => {
                let raw = match incoming {
                    BinaryIncoming::Frame(bytes) => bytes,
                    BinaryIncoming::TooLarge => {
                        end(&mut socket, CLOSE_TOO_LARGE, "message too large", gate.as_ref()).await;
                        return;
                    }
                    BinaryIncoming::Closed => return,
                };
                let frame = match decode_frame_with_limit::<ClientFrame>(&raw, max_decode) {
                    Ok(frame) => frame,
                    Err(error) => {
                        let defect = ServerFrame::Defect {
                            defect_json: to_json_bytes(&error_defect(
                                "ConnServerProtocolError",
                                format!("invalid binary v3 frame: {error}"),
                            )),
                        };
                        if let Ok(bytes) = encode_frame(&defect)
                            && !write_gated(&mut socket, StreamLane::Urgent, bytes, gate.as_ref()).await
                        {
                            return;
                        }
                        continue;
                    }
                };
                let reply: Option<(StreamLane, ServerFrame)> = match frame {
                    ClientFrame::Auth { .. } => None,
                    ClientFrame::Ping { nonce } => Some((StreamLane::Urgent, ServerFrame::Pong { nonce })),
                    ClientFrame::Eof => {
                        ended = true;
                        None
                    }
                    ClientFrame::Ack { request_id } => {
                        if let Some(acks) = calls.0.get(&request_id).and_then(|c| c.acks.as_ref()) {
                            let _ = acks.try_send(());
                        }
                        None
                    }
                    ClientFrame::Interrupt { request_id } => match calls.0.remove(&request_id) {
                        Some(call) => {
                            call.task.abort();
                            (!call.silent).then(|| {
                                (
                                    call.lane,
                                    ServerFrame::Exit {
                                        request_id,
                                        exit: RpcExit::interrupt(),
                                    },
                                )
                            })
                        }
                        None => Some((
                            StreamLane::Urgent,
                            ServerFrame::Exit {
                                request_id,
                                exit: RpcExit::interrupt(),
                            },
                        )),
                    },
                    ClientFrame::BulkPayload { request_id, data } => Some((
                        StreamLane::Bulk,
                        ServerFrame::BulkAck {
                            request_id,
                            received_bytes: data.len() as u64,
                        },
                    )),
                    ClientFrame::FetchTurns {
                        request_id,
                        thread_id,
                        before_turn_idx,
                        limit,
                    } if !ended && !calls.0.contains_key(&request_id) => {
                        if !pass(gate.as_ref()).await {
                            revoke(&mut socket).await;
                            return;
                        }
                        start_fetch_turns(
                            request_id,
                            thread_id,
                            before_turn_idx,
                            limit,
                            &context,
                            engine.clone(),
                            turn_hub.clone(),
                            &outbox,
                            &mut calls,
                            gate.as_ref(),
                        );
                        None
                    }
                    ClientFrame::FetchTurns { .. } => None,
                    ClientFrame::SyncThread {
                        request_id,
                        thread_id,
                        have_turn_idx,
                    } if !ended && !calls.0.contains_key(&request_id) => {
                        if !pass(gate.as_ref()).await {
                            revoke(&mut socket).await;
                            return;
                        }
                        start_sync_thread(
                            request_id,
                            thread_id,
                            have_turn_idx,
                            &context,
                            turn_hub.clone(),
                            &outbox,
                            &mut calls,
                            gate.as_ref(),
                        );
                        None
                    }
                    ClientFrame::SyncThread { .. } => None,
                    ClientFrame::Request(request) if ended || calls.0.contains_key(&request.id) => None,
                    ClientFrame::Request(request) => {
                        if !pass(gate.as_ref()).await {
                            revoke(&mut socket).await;
                            return;
                        }
                        let rpc_lane = StreamLane::for_rpc_tag(&request.tag);
                        start_rpc(
                            request,
                            rpc_lane,
                            &table,
                            &context,
                            &outbox,
                            &mut calls,
                            gate.as_ref(),
                        )
                        .map(|f| (StreamLane::for_server_frame_in_rpc(&f, rpc_lane), f))
                    }
                };
                if let Some((lane, reply)) = reply
                    && let Ok(bytes) = encode_frame(&reply)
                    && !write_gated(&mut socket, lane, bytes, gate.as_ref()).await
                {
                    return;
                }
            }
            () = &mut gate_closed => {
                revoke(&mut socket).await;
                return;
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "task spawn needs explicit request parameters, engine/turn_hub handles, outbox, and gate"
)]
fn start_fetch_turns(
    request_id: WireRequestId,
    thread_id: String,
    before_turn_idx: Option<u64>,
    limit: u32,
    context: &CallContext,
    engine: Option<Arc<dyn conn_engine::Engine>>,
    turn_hub: Option<Arc<conn_engine::ThreadActorHub>>,
    outbox: &mpsc::Sender<Out>,
    calls: &mut Calls,
    gate: Option<&SessionGate>,
) {
    let scope_result = crate::scopes::check_scope(crate::scopes::ORCHESTRATION_READ, context);
    let gate = gate.cloned();
    let outbox = outbox.clone();
    let task_id = request_id.clone();
    let task = tokio::spawn(async move {
        let _gate = gate;
        if let Err(failure) = scope_result {
            let _ = outbox
                .send(finish(task_id, false, StreamLane::Bulk, Err(failure)))
                .await;
            return;
        }
        // Fast path (M2.3): serve contiguous turn blobs directly from TurnStore without JSON.
        if let Some(hub) = turn_hub.as_ref() {
            match hub.fetch_turns(&thread_id, before_turn_idx, limit).await {
                Ok(Some(snapshot)) => {
                    let frame = ServerFrame::Snapshot {
                        request_id: task_id.clone(),
                        snapshot,
                    };
                    if let Ok(bytes) = encode_frame(&frame) {
                        let _ = outbox
                            .send(Out::Exit {
                                id: task_id,
                                lane: StreamLane::Bulk,
                                bytes,
                            })
                            .await;
                    }
                    return;
                }
                Ok(None) => {
                    // Thread not in v3 turn store yet; fall through to legacy v2 projection.
                }
                Err(error) => {
                    let exit = ServerFrame::Exit {
                        request_id: task_id.clone(),
                        exit: RpcExit::Failure {
                            cause: vec![RpcCause::Die {
                                defect_json: to_json_bytes(&error_defect(
                                    "ConnServerFetchTurnsError",
                                    error,
                                )),
                            }],
                        },
                    };
                    if let Ok(bytes) = encode_frame(&exit) {
                        let _ = outbox
                            .send(Out::Exit {
                                id: task_id,
                                lane: StreamLane::Bulk,
                                bytes,
                            })
                            .await;
                    }
                    return;
                }
            }
        }
        let Some(engine) = engine else {
            let exit = ServerFrame::Exit {
                request_id: task_id.clone(),
                exit: RpcExit::Failure {
                    cause: vec![RpcCause::Die {
                        defect_json: to_json_bytes(&error_defect(
                            "ConnServerNotSupported",
                            "engine unavailable for FetchTurns",
                        )),
                    }],
                },
            };
            if let Ok(bytes) = encode_frame(&exit) {
                let _ = outbox
                    .send(Out::Exit {
                        id: task_id,
                        lane: StreamLane::Bulk,
                        bytes,
                    })
                    .await;
            }
            return;
        };
        match engine
            .get_thread_projection(conn_contract::ThreadId(thread_id.clone()))
            .await
        {
            Ok(projection) => {
                let snapshot =
                    projection_to_thread_snapshot(&thread_id, &projection, before_turn_idx, limit);
                let frame = ServerFrame::Snapshot {
                    request_id: task_id.clone(),
                    snapshot,
                };
                if let Ok(bytes) = encode_frame(&frame) {
                    let _ = outbox
                        .send(Out::Exit {
                            id: task_id,
                            lane: StreamLane::Bulk,
                            bytes,
                        })
                        .await;
                }
            }
            Err(error) => {
                let exit = ServerFrame::Exit {
                    request_id: task_id.clone(),
                    exit: RpcExit::Failure {
                        cause: vec![RpcCause::Die {
                            defect_json: to_json_bytes(&error_defect(
                                "ConnServerFetchTurnsError",
                                format!("{error:?}"),
                            )),
                        }],
                    },
                };
                if let Ok(bytes) = encode_frame(&exit) {
                    let _ = outbox
                        .send(Out::Exit {
                            id: task_id,
                            lane: StreamLane::Bulk,
                            bytes,
                        })
                        .await;
                }
            }
        }
    });
    calls.0.insert(
        request_id,
        Call {
            task: task.abort_handle(),
            acks: None,
            lane: StreamLane::Bulk,
            silent: false,
        },
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "task spawn needs explicit request parameters, context, turn_hub, outbox, calls, and gate"
)]
fn start_sync_thread(
    request_id: WireRequestId,
    thread_id: String,
    have_turn_idx: Option<u64>,
    context: &CallContext,
    turn_hub: Option<Arc<conn_engine::ThreadActorHub>>,
    outbox: &mpsc::Sender<Out>,
    calls: &mut Calls,
    gate: Option<&SessionGate>,
) {
    let scope_result = crate::scopes::check_scope(crate::scopes::ORCHESTRATION_READ, context);
    let gate = gate.cloned();
    let outbox = outbox.clone();
    let task_id = request_id.clone();
    let task = tokio::spawn(async move {
        let _gate = gate;
        if let Err(failure) = scope_result {
            let _ = outbox
                .send(finish(task_id, false, StreamLane::Realtime, Err(failure)))
                .await;
            return;
        }
        let Some(hub) = turn_hub else {
            let exit = ServerFrame::Exit {
                request_id: task_id.clone(),
                exit: RpcExit::Failure {
                    cause: vec![RpcCause::Die {
                        defect_json: to_json_bytes(&error_defect(
                            "ConnServerNotSupported",
                            "turn_hub unavailable for SyncThread",
                        )),
                    }],
                },
            };
            if let Ok(bytes) = encode_frame(&exit) {
                let _ = outbox
                    .send(Out::Exit {
                        id: task_id,
                        lane: StreamLane::Realtime,
                        bytes,
                    })
                    .await;
            }
            return;
        };

        let mut sub = match hub.subscribe_sync(&thread_id, have_turn_idx).await {
            Ok(sub) => sub,
            Err(error) => {
                let exit = ServerFrame::Exit {
                    request_id: task_id.clone(),
                    exit: RpcExit::Failure {
                        cause: vec![RpcCause::Die {
                            defect_json: to_json_bytes(&error_defect(
                                "ConnServerSyncThreadError",
                                error,
                            )),
                        }],
                    },
                };
                if let Ok(bytes) = encode_frame(&exit) {
                    let _ = outbox
                        .send(Out::Exit {
                            id: task_id,
                            lane: StreamLane::Realtime,
                            bytes,
                        })
                        .await;
                }
                return;
            }
        };

        // Send initial catch-up (`settled_turns > have_turn_idx` + in-RAM `live_snapshot`) on
        // Stream 1 (`Realtime`) so subsequent `ServerFrame::Live` deltas and closing `Exit`
        // stay strictly ordered on the same QUIC lane.
        let catchup = ServerFrame::SyncCatchup {
            request_id: task_id.clone(),
            thread_id: sub.thread_id,
            next_turn_idx: sub.next_turn_idx,
            settled_turns: sub.settled_turns,
            live_snapshot: sub.live_snapshot,
        };
        if let Ok(bytes) = encode_frame(&catchup)
            && outbox
                .send(Out::Frame {
                    id: task_id.clone(),
                    lane: StreamLane::Realtime,
                    bytes,
                })
                .await
                .is_err()
        {
            return;
        }

        while let Some(live) = sub.live_rx.recv().await {
            let frame = ServerFrame::Live {
                request_id: task_id.clone(),
                frame: live,
            };
            let Ok(bytes) = encode_frame(&frame) else {
                break;
            };
            if outbox
                .send(Out::Frame {
                    id: task_id.clone(),
                    lane: StreamLane::Realtime,
                    bytes,
                })
                .await
                .is_err()
            {
                return;
            }
        }

        let exit = ServerFrame::Exit {
            request_id: task_id.clone(),
            exit: RpcExit::success(b"null".to_vec()),
        };
        if let Ok(bytes) = encode_frame(&exit) {
            let _ = outbox
                .send(Out::Exit {
                    id: task_id,
                    lane: StreamLane::Realtime,
                    bytes,
                })
                .await;
        }
    });
    calls.0.insert(
        request_id,
        Call {
            task: task.abort_handle(),
            acks: None,
            lane: StreamLane::Realtime,
            silent: false,
        },
    );
}

fn start_rpc(
    request: RpcRequest,
    rpc_lane: StreamLane,
    table: &MethodTable,
    context: &CallContext,
    outbox: &mpsc::Sender<Out>,
    calls: &mut Calls,
    gate: Option<&SessionGate>,
) -> Option<ServerFrame> {
    let gate = gate.cloned();
    let RpcRequest {
        id,
        tag,
        payload_json,
        headers,
        is_notification,
        discard,
    } = request;
    let silent = is_notification || discard;
    let Some(handler) = table.get(&tag).cloned() else {
        return (!is_notification).then(|| ServerFrame::Exit {
            request_id: id,
            exit: not_supported_rpc_exit(&tag),
        });
    };
    let payload: Value = if payload_json.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice(&payload_json) {
            Ok(val) => val,
            Err(error) => {
                return (!is_notification).then(|| ServerFrame::Exit {
                    request_id: id,
                    exit: RpcExit::Failure {
                        cause: vec![RpcCause::Die {
                            defect_json: to_json_bytes(&error_defect(
                                "ConnServerProtocolError",
                                format!("invalid rpc payload json for `{tag}`: {error}"),
                            )),
                        }],
                    },
                });
            }
        }
    };
    let thread_id_hint = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut ctx = context.clone();
    ctx.headers.extend(headers);
    let outbox = outbox.clone();
    let (task, acks) = match handler {
        Handler::Unary(handler) => {
            let task_id = id.clone();
            let task = tokio::spawn(async move {
                let _gate = gate;
                let result = handler(ctx, payload).await;
                let _ = outbox.send(finish(task_id, silent, rpc_lane, result)).await;
            });
            (task, None)
        }
        Handler::Stream(handler) => {
            let (ack_tx, ack_rx) = mpsc::channel(ack_window::MAX_PENDING_CHUNKS);
            let window = Window::for_tag(&tag);
            let task_id = id.clone();
            let task = tokio::spawn(async move {
                let _gate = gate;
                let result = match handler(ctx, payload).await {
                    Ok(items) => {
                        let acks = (!silent).then_some(ack_rx);
                        match stream(
                            &task_id,
                            thread_id_hint.as_deref(),
                            rpc_lane,
                            items,
                            &outbox,
                            acks,
                            window,
                        )
                        .await
                        {
                            None => Ok(Value::Null),
                            Some(failure) => Err(failure),
                        }
                    }
                    Err(failure) => Err(failure),
                };
                let _ = outbox.send(finish(task_id, silent, rpc_lane, result)).await;
            });
            (task, (!silent).then_some(ack_tx))
        }
    };
    calls.0.insert(
        id.clone(),
        Call {
            task: task.abort_handle(),
            acks,
            lane: rpc_lane,
            silent,
        },
    );
    (discard && !is_notification).then(|| ServerFrame::Exit {
        request_id: id,
        exit: RpcExit::success(b"null".to_vec()),
    })
}

fn finish(
    id: WireRequestId,
    silent: bool,
    rpc_lane: StreamLane,
    result: Result<Value, Failure>,
) -> Out {
    if silent {
        return Out::Done { id };
    }
    let exit = result_to_rpc_exit(result);
    let frame = ServerFrame::Exit {
        request_id: id.clone(),
        exit,
    };
    let lane = StreamLane::for_server_frame_in_rpc(&frame, rpc_lane);
    let bytes = encode_frame(&frame).unwrap_or_default();
    Out::Exit { id, lane, bytes }
}

async fn stream(
    id: &WireRequestId,
    thread_id_hint: Option<&str>,
    rpc_lane: StreamLane,
    mut items: ItemStream,
    outbox: &mpsc::Sender<Out>,
    mut acks: Option<mpsc::Receiver<()>>,
    window: Window,
) -> Option<Failure> {
    let mut pending: VecDeque<usize> = VecDeque::new();
    let mut held: Option<Value> = None;
    loop {
        if let Some(acks) = acks.as_mut() {
            while acks.try_recv().is_ok() {
                pending.pop_front();
            }
            while window.is_full(&pending) {
                acks.recv().await?;
                pending.pop_front();
            }
        }
        let first = match held.take() {
            Some(value) => value,
            None => match items.recv().await {
                None => return None,
                Some(Err(failure)) => return Some(failure),
                Some(Ok(value)) => value,
            },
        };
        let mut bytes = ack_window::queued_size(&first);
        let mut values = vec![first];
        let mut failure = None;
        while values.len() < MAX_CHUNK_VALUES {
            match items.try_recv() {
                Ok(Ok(value)) => {
                    if window == Window::Bytes {
                        let size = ack_window::queued_size(&value);
                        if bytes + size > ack_window::MAX_PENDING_BYTES {
                            held = Some(value);
                            break;
                        }
                        bytes += size;
                    }
                    values.push(value);
                }
                Ok(Err(error)) => {
                    failure = Some(error);
                    break;
                }
                Err(_) => break,
            }
        }
        if acks.is_some() {
            let charged_size = (window == Window::Bytes).then(|| ack_window::chunk_size(&values));
            let server_frame = build_stream_server_frame(id, thread_id_hint, values);
            let lane = StreamLane::for_server_frame_in_rpc(&server_frame, rpc_lane);
            let encoded = match encode_frame(&server_frame) {
                Ok(bytes) => bytes,
                Err(_) => return Some(Failure::die("failed to encode conn-proto stream frame")),
            };
            pending.push_back(charged_size.unwrap_or(encoded.len()));
            let out = Out::Frame {
                id: id.clone(),
                lane,
                bytes: encoded,
            };
            if outbox.send(out).await.is_err() {
                return None;
            }
        }
        if failure.is_some() {
            return failure;
        }
    }
}

/// Converts a batch of stream items into either a direct [`ServerFrame::Live`] (for a single
/// ephemeral live preview frame — minimum wire overhead on Stream 1) or a [`ServerFrame::Chunk`].
fn build_stream_server_frame(
    id: &WireRequestId,
    thread_id_hint: Option<&str>,
    mut values: Vec<Value>,
) -> ServerFrame {
    if values.len() == 1
        && let Some(live) = value_to_live_frame(&values[0], thread_id_hint)
    {
        return ServerFrame::Live {
            request_id: id.clone(),
            frame: live,
        };
    }
    let items = values
        .drain(..)
        .map(|value| {
            if let Some(live) = value_to_live_frame(&value, thread_id_hint) {
                StreamChunkItem::Live(live)
            } else {
                StreamChunkItem::JsonBytes(to_json_bytes(&value))
            }
        })
        .collect();
    ServerFrame::Chunk {
        request_id: id.clone(),
        items,
    }
}

/// Converts a `kind == "livePreview"` engine item into a canonical binary [`LiveFrame`].
pub(crate) fn value_to_live_frame(
    value: &Value,
    thread_id_hint: Option<&str>,
) -> Option<LiveFrame> {
    if value.get("kind").and_then(Value::as_str) != Some("livePreview") {
        return None;
    }
    let action = value.get("action").and_then(Value::as_str)?;
    let item_id = value.get("itemId").and_then(Value::as_str)?.to_owned();
    let epoch = value.get("epoch").and_then(Value::as_u64)?;
    let thread_id = thread_id_hint.unwrap_or_default().to_owned();
    let run_id = value
        .get("runId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let kind = value
        .get("itemType")
        .and_then(Value::as_str)
        .map(TurnItemKind::from_item_type)
        .unwrap_or(TurnItemKind::AssistantMessage);

    match action {
        "append" => Some(LiveFrame::Append {
            thread_id,
            item_id,
            run_id,
            kind,
            epoch,
            offset: value.get("offset").and_then(Value::as_u64).unwrap_or(0),
            delta: value
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        "replace" => {
            let item_shell_json = value.get("item").map(to_json_bytes);
            Some(LiveFrame::Replace {
                thread_id,
                item_id,
                run_id,
                kind,
                ordinal: value.get("ordinal").and_then(Value::as_i64),
                epoch,
                text: value
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                item_shell_json,
            })
        }
        "clear" => Some(LiveFrame::Clear {
            thread_id,
            item_id: Some(item_id),
            epoch,
        }),
        _ => None,
    }
}

/// Projects an `Engine::get_thread_projection` JSON document into a canonical [`ThreadSnapshot`].
pub(crate) fn projection_to_thread_snapshot(
    thread_id: &str,
    projection: &Value,
    before_turn_idx: Option<u64>,
    limit: u32,
) -> ThreadSnapshot {
    let snapshot_sequence = projection
        .get("snapshotSequence")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let thread = projection.get("thread").unwrap_or(projection);
    let mut turns = Vec::new();

    if let Some(messages) = thread.get("messages").and_then(Value::as_array) {
        for (idx, msg) in messages.iter().enumerate() {
            let role = msg
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("assistant");
            let kind = match role {
                "user" => TurnItemKind::UserMessage,
                "assistant" => TurnItemKind::AssistantMessage,
                "system" => TurnItemKind::SystemNotice,
                other => TurnItemKind::Other(other.to_owned()),
            };
            let item_id = msg
                .get("id")
                .and_then(Value::as_str)
                .map_or_else(|| format!("msg-{idx}"), str::to_owned);
            let turn_id = msg
                .get("turnId")
                .and_then(Value::as_str)
                .map_or_else(|| format!("turn-{idx}"), str::to_owned);
            let text = msg
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let streaming = msg
                .get("streaming")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            turns.push(Turn {
                turn_idx: idx as u64,
                turn_id: turn_id.clone(),
                thread_id: thread_id.to_owned(),
                status: if streaming {
                    TurnStatus::Running
                } else {
                    TurnStatus::Completed
                },
                created_at_ms: 0,
                completed_at_ms: (!streaming).then_some(0),
                items: vec![TurnItem {
                    id: item_id,
                    turn_id: Some(turn_id),
                    run_id: msg.get("runId").and_then(Value::as_str).map(str::to_owned),
                    ordinal: Some(idx as i64),
                    kind,
                    status: if streaming {
                        TurnItemStatus::Streaming
                    } else {
                        TurnItemStatus::Completed
                    },
                    text,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                    metadata_json: None,
                }],
            });
        }
    }

    let total_turns = turns.len() as u64;
    if let Some(before) = before_turn_idx {
        turns.retain(|t| t.turn_idx < before);
    }
    let has_more_history = if limit > 0 && turns.len() > limit as usize {
        let keep_from = turns.len() - limit as usize;
        turns.drain(..keep_from);
        true
    } else {
        false
    };

    ThreadSnapshot {
        thread_id: thread_id.to_owned(),
        snapshot_sequence,
        total_turns,
        has_more_history,
        turns,
    }
}

fn result_to_rpc_exit(result: Result<Value, Failure>) -> RpcExit {
    match result {
        Ok(value) => RpcExit::Success {
            value_json: to_json_bytes(&value),
        },
        Err(Failure::Fail(error)) => RpcExit::Failure {
            cause: vec![RpcCause::Fail {
                error_json: to_json_bytes(&error),
            }],
        },
        Err(Failure::Die(defect)) => RpcExit::Failure {
            cause: vec![RpcCause::Die {
                defect_json: to_json_bytes(&defect),
            }],
        },
    }
}

fn not_supported_rpc_exit(tag: &str) -> RpcExit {
    RpcExit::Failure {
        cause: vec![RpcCause::Die {
            defect_json: to_json_bytes(&error_defect(
                "ConnServerNotSupported",
                format!("conn-server does not support `{tag}` yet"),
            )),
        }],
    }
}

fn to_json_bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec())
}
