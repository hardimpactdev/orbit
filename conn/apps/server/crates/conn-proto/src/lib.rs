#![forbid(unsafe_code)]

//! Pure-Rust binary wire protocol (`postcard` + `lz4_flex` > 4 KiB) and canonical
//! turn/live-streaming/RPC frame types shared by `conn-server`, `conn-client`, GPUI (`conn-app`),
//! and iOS (`conn-ffi`).

mod codec;
mod frame;
mod turn;

pub use codec::{
    COMPRESSION_THRESHOLD_BYTES, DEFAULT_MAX_DECODED_BYTES, FLAG_LZ4, FLAG_RAW,
    LENGTH_PREFIX_BYTES, MAX_WIRE_FRAME_BYTES, ProtoError, STORAGE_BLOB_FORMAT_V1, decode_frame,
    decode_frame_with_limit, decode_versioned_blob, encode_frame, encode_frame_checked,
    encode_frame_with_threshold, encode_length_prefixed, encode_versioned_blob,
    parse_length_prefix,
};
pub use frame::{
    ClientFrame, ORCHESTRATION_PROTOCOL_V2, ORCHESTRATION_PROTOCOL_V3, PROTOCOL_VERSION_V2,
    PROTOCOL_VERSION_V3, QUIC_ALPN, QUIC_ALPN_STR, QuicEndpointInfo, RpcCause, RpcExit, RpcRequest,
    ServerFrame, StreamChunkItem, StreamLane, TransportKind, WireRequestId,
};
pub use turn::{
    LiveFrame, ThreadPruneState, ThreadSnapshot, Turn, TurnBatch, TurnItem, TurnItemKind,
    TurnItemStatus, TurnSegment, TurnStatus,
};
