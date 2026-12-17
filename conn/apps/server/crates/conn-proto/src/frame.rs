//! Binary RPC frames, prioritized QUIC stream lanes, and transport discovery metadata.

use serde::{Deserialize, Serialize};

use crate::turn::{LiveFrame, ThreadSnapshot, Turn, TurnBatch};

/// Legacy JSON WebSocket orchestration protocol version.
pub const PROTOCOL_VERSION_V2: u32 = 2;

/// Binary `conn-proto` orchestration protocol version (`orchestrationProtocol=3`).
pub const PROTOCOL_VERSION_V3: u32 = 3;

/// Query parameter value for JSON WS v2.
pub const ORCHESTRATION_PROTOCOL_V2: &str = "2";

/// Query parameter value for binary WS v3.
pub const ORCHESTRATION_PROTOCOL_V3: &str = "3";

/// ALPN identifier negotiated by `conn-server` and `conn-client` over QUIC (`quinn`).
pub const QUIC_ALPN_STR: &str = "conn-v3";

/// Byte slice form of [`QUIC_ALPN_STR`].
pub const QUIC_ALPN: &[u8] = b"conn-v3";

/// Active transport selected for a Conn client/server session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransportKind {
    /// Legacy JSON WebSocket (`orchestrationProtocol=2`).
    WebSocketJsonV2,
    /// Opt-in binary `postcard` + LZ4 WebSocket (`orchestrationProtocol=3`).
    WebSocketBinaryV3,
    /// Cert-pinned QUIC (`quinn`) with 3 prioritized streams (`conn-proto` v3).
    QuicV3,
}

impl TransportKind {
    /// Short human-readable label for logs and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WebSocketJsonV2 => "ws-v2-json",
            Self::WebSocketBinaryV3 => "ws-v3-binary",
            Self::QuicV3 => "quic-v3",
        }
    }
}

/// QUIC endpoint discovery record published under `"quic"` in `/.well-known/t3/environment`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuicEndpointInfo {
    /// UDP port bound by `conn-server`'s `quinn` listener.
    pub port: u16,
    /// Lowercase hex SHA-256 fingerprint of the server's leaf X.509 DER certificate.
    pub cert_sha256: String,
    /// ALPN protocol token (`"conn-v3"`).
    pub alpn: String,
}

/// Prioritized QUIC stream lanes eliminating TCP head-of-line blocking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum StreamLane {
    /// Stream 0: Urgent RPCs (`SendTurn`, `Stop`, `Steer`, approvals, runtime requests, Ping/Pong, Ack, Interrupt).
    Urgent = 0,
    /// Stream 1: Realtime streaming deltas (`LiveFrame`).
    Realtime = 1,
    /// Stream 2: Bulk transfers (`ThreadSnapshot`, `TurnBatch`, git diffs, terminal output, file uploads).
    Bulk = 2,
}

impl StreamLane {
    /// Quinn priority weight for this lane (higher values are scheduled first).
    #[must_use]
    pub const fn quic_priority(self) -> i32 {
        match self {
            Self::Urgent => 100,
            Self::Realtime => 50,
            Self::Bulk => 0,
        }
    }

    /// Parses the 1-byte stream preamble identifying a QUIC bidirectional lane.
    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Urgent),
            1 => Some(Self::Realtime),
            2 => Some(Self::Bulk),
            _ => None,
        }
    }

    /// Classifies an RPC method tag into its default QUIC [`StreamLane`].
    #[must_use]
    pub fn for_rpc_tag(tag: &str) -> Self {
        match tag {
            "orchestration.getFullThreadDiff"
            | "orchestration.getTurnDiff"
            | "orchestration.getArchivedShellSnapshot"
            | "orchestration.getOlderSettledThreads"
            | "terminal.attach"
            | "terminal.observe"
            | "git.diff"
            | "git.status"
            | "files.read"
            | "files.list" => Self::Bulk,
            _ => Self::Urgent,
        }
    }

    /// Classifies an outbound [`ClientFrame`] onto its QUIC [`StreamLane`].
    #[must_use]
    pub fn for_client_frame(frame: &ClientFrame) -> Self {
        match frame {
            ClientFrame::BulkPayload { .. } | ClientFrame::FetchTurns { .. } => Self::Bulk,
            ClientFrame::Request(req) => Self::for_rpc_tag(&req.tag),
            ClientFrame::Auth { .. }
            | ClientFrame::Ack { .. }
            | ClientFrame::Interrupt { .. }
            | ClientFrame::SyncThread { .. }
            | ClientFrame::Ping { .. }
            | ClientFrame::Eof => Self::Urgent,
        }
    }

    /// Classifies an outbound [`ServerFrame`] onto its QUIC [`StreamLane`].
    #[must_use]
    pub fn for_server_frame(frame: &ServerFrame) -> Self {
        match frame {
            ServerFrame::Live { .. } | ServerFrame::SyncCatchup { .. } => Self::Realtime,
            ServerFrame::Snapshot { .. }
            | ServerFrame::TurnBatch { .. }
            | ServerFrame::BulkAck { .. } => Self::Bulk,
            ServerFrame::Chunk { items, .. } => {
                if !items.is_empty()
                    && items
                        .iter()
                        .all(|item| matches!(item, StreamChunkItem::Live(_)))
                {
                    Self::Realtime
                } else {
                    let approx_bytes: usize = items
                        .iter()
                        .map(|item| match item {
                            StreamChunkItem::JsonBytes(b) => b.len(),
                            StreamChunkItem::Snapshot(_) | StreamChunkItem::Turns(_) => {
                                crate::COMPRESSION_THRESHOLD_BYTES + 1
                            }
                            StreamChunkItem::Live(_) => 64,
                        })
                        .sum();
                    if approx_bytes > crate::COMPRESSION_THRESHOLD_BYTES {
                        Self::Bulk
                    } else {
                        Self::Urgent
                    }
                }
            }
            ServerFrame::Exit { exit, .. } => {
                let bytes = match exit {
                    RpcExit::Success { value_json } => value_json.len(),
                    RpcExit::Failure { .. } => 0,
                };
                if bytes > crate::COMPRESSION_THRESHOLD_BYTES {
                    Self::Bulk
                } else {
                    Self::Urgent
                }
            }
            ServerFrame::AuthOk { .. }
            | ServerFrame::AuthErr { .. }
            | ServerFrame::Defect { .. }
            | ServerFrame::Pong { .. } => Self::Urgent,
        }
    }
}

/// Request identifier echoed back on stream chunks and exits.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireRequestId {
    Number(i64),
    String(String),
}

/// Binary RPC invocation frame compatible with all registered `conn-server` methods.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: WireRequestId,
    pub tag: String,
    /// UTF-8 JSON bytes for the method's contract payload.
    pub payload_json: Vec<u8>,
    pub headers: Vec<(String, String)>,
    pub is_notification: bool,
    pub discard: bool,
}

/// Failure cause inside an [`RpcExit::Failure`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RpcCause {
    Fail { error_json: Vec<u8> },
    Die { defect_json: Vec<u8> },
    Interrupt { fiber_id: Option<i64> },
}

/// Terminal result of a unary RPC or stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RpcExit {
    Success { value_json: Vec<u8> },
    Failure { cause: Vec<RpcCause> },
}

impl RpcExit {
    /// Builds a successful exit from raw UTF-8 JSON bytes.
    #[must_use]
    pub const fn success(value_json: Vec<u8>) -> Self {
        Self::Success { value_json }
    }

    /// Builds an interrupt exit.
    #[must_use]
    pub fn interrupt() -> Self {
        Self::Failure {
            cause: vec![RpcCause::Interrupt { fiber_id: None }],
        }
    }
}

/// One item carried inside a [`ServerFrame::Chunk`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamChunkItem {
    /// Native binary live preview delta (zero JSON on the streaming hot path).
    Live(LiveFrame),
    /// Native binary thread snapshot.
    Snapshot(ThreadSnapshot),
    /// Native binary turn batch.
    Turns(TurnBatch),
    /// UTF-8 JSON payload for generic contract streams (Shell, ServerConfig, Thread durable events, etc.).
    JsonBytes(Vec<u8>),
}

/// Every frame a `conn-proto` v3 client sends to `conn-server`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientFrame {
    /// First frame on QUIC Stream 0 authenticating the connection with a paired bearer token.
    Auth {
        bearer_token: String,
        protocol_version: u32,
    },
    /// Standard RPC request (unary or stream).
    Request(RpcRequest),
    /// Stream backpressure acknowledgement.
    Ack { request_id: WireRequestId },
    /// Cancels an in-flight request or stream.
    Interrupt { request_id: WireRequestId },
    /// Native binary turn fetch / snapshot request (zero JSON boilerplate).
    FetchTurns {
        request_id: WireRequestId,
        thread_id: String,
        before_turn_idx: Option<u64>,
        limit: u32,
    },
    /// Multi-device mid-turn sync subscription (`{ thread_id, have_turn_idx }`):
    /// server responds with [`ServerFrame::SyncCatchup`] (settled turns `> have_turn_idx` +
    /// in-RAM `LiveTurn` snapshot) followed by streaming [`ServerFrame::Live`] deltas.
    SyncThread {
        request_id: WireRequestId,
        thread_id: String,
        have_turn_idx: Option<u64>,
    },
    /// Bulk binary payload transferred on Stream 2 (uploads, diffs, HoL-blocking probes).
    BulkPayload {
        request_id: WireRequestId,
        data: Vec<u8>,
    },
    /// Keepalive ping echoed back as [`ServerFrame::Pong`].
    Ping { nonce: u64 },
    /// Graceful half-close.
    Eof,
}

/// Every frame `conn-server` sends to a `conn-proto` v3 client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerFrame {
    /// QUIC authentication succeeded.
    AuthOk {
        protocol_version: u32,
        environment_id: String,
    },
    /// QUIC authentication failed.
    AuthErr { code: String, message: String },
    /// Direct hot-path single live delta frame (Stream 1 on QUIC, binary message on WS v3).
    Live {
        request_id: WireRequestId,
        frame: LiveFrame,
    },
    /// Native binary canonical thread snapshot (Stream 2 on QUIC, binary message on WS v3).
    Snapshot {
        request_id: WireRequestId,
        snapshot: ThreadSnapshot,
    },
    /// Native binary turn batch (Stream 2 on QUIC, binary message on WS v3).
    TurnBatch {
        request_id: WireRequestId,
        batch: TurnBatch,
    },
    /// Initial catch-up for [`ClientFrame::SyncThread`] carrying settled turns strictly after
    /// `have_turn_idx` plus the exact in-RAM `LiveTurn` snapshot before subsequent live deltas.
    SyncCatchup {
        request_id: WireRequestId,
        thread_id: String,
        next_turn_idx: u64,
        settled_turns: Vec<Turn>,
        live_snapshot: Vec<LiveFrame>,
    },
    /// Stream chunk carrying one or more items.
    Chunk {
        request_id: WireRequestId,
        items: Vec<StreamChunkItem>,
    },
    /// Terminal frame of a unary RPC or stream.
    Exit {
        request_id: WireRequestId,
        exit: RpcExit,
    },
    /// Acknowledgement for a [`ClientFrame::BulkPayload`].
    BulkAck {
        request_id: WireRequestId,
        received_bytes: u64,
    },
    /// Connection-level protocol defect.
    Defect { defect_json: Vec<u8> },
    /// Keepalive pong matching [`ClientFrame::Ping`].
    Pong { nonce: u64 },
}
