//! Desktop-private wire protocol between Commander (`conn-app`) and the persistent web-panel
//! service (`conn-panel-service`).
//!
//! The protocol has two layers, both carried in the raw frames of `conn-web`'s authenticated Unix
//! socket (at most [`MAX_FRAME_BYTES`] each):
//!
//! - The **preamble** ([`Preamble`], [`HelloReply`]): one JSON document per raw frame. Its
//!   encoding is frozen across every protocol version so that any Commander and any service can
//!   tell each other they do not match. The peers proceed only when
//!   `(protocol_version, channel)` match exactly; there is no compatibility layer between
//!   versions.
//! - The **control messages** ([`ShellToService`], [`ServiceToShell`]) and the session types
//!   they carry, sent through the bounded chunked codec ([`Chunker`], [`Reassembler`]): a JSON
//!   metadata document and a raw byte body beside it, split into chunks of at most
//!   [`MAX_CHUNK_PAYLOAD_BYTES`]. They change only together with
//!   [`PANEL_SERVICE_PROTOCOL_VERSION`]; `tests/schema_fingerprint.rs` fails when a wire type
//!   changes without a version bump.
//!
//! This crate holds no I/O and no `unsafe`.

#![forbid(unsafe_code)]

mod codec;
mod preamble;
mod relay;
mod session;

pub use codec::{
    CHUNK_HEADER_BYTES, Chunker, CodecError, Frames, MAX_CHUNK_PAYLOAD_BYTES, MAX_FRAME_BYTES,
    MAX_MESSAGE_BYTES, Message, Reassembler, decode_preamble, encode_preamble,
};
pub use preamble::{Hello, HelloReply, Preamble, ShutdownReason, negotiate};
pub use relay::{
    ApiHeader, ApiResponse, BodyEncoding, ForwardKind, ForwardOutcome, ForwardedRequestId,
    HostPanelAction, MAX_PROMPT_BYTES, NO_CONNECTION_ERROR, OrbitTasksStatus, PullRequestCodeFile,
    PullRequestCodeTarget, PullRequestDiffInput, ReviewDiffChangeType, SseEvent, SseEventName,
    is_conn_rpc_allowed, is_http_or_https_url, validate_host_action,
};
pub use session::{
    BridgeSessionId, CefHostIncarnation, CloseReason, ErrorCode, McpContextConfig, McpEditorScope,
    OrbitRoute, RequestId, RequestsScopeConfig, ServiceToShell, SessionCapabilities, SessionConfig,
    SessionSnapshot, ShellToService, WebMcpInvocationKey,
};

/// Version of the control-message schema. Bump it with every change to a wire type, and update
/// the fingerprint pinned in `tests/schema_fingerprint.rs` in the same commit.
pub const PANEL_SERVICE_PROTOCOL_VERSION: u32 = 5;
