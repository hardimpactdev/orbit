//! Desktop-private wire protocol between Commander (`conn-app`) and the persistent CEF host.
//!
//! The protocol has two layers:
//!
//! - The **preamble** ([`Preamble`]): `HELLO` and `SHUTDOWN`. Its encoding is frozen across every
//!   protocol version so that any Commander and any host can tell each other they do not match.
//!   The peers proceed only when `(protocol_version, cef_archive_sha256, channel)` match exactly;
//!   there is no compatibility layer between versions.
//! - The **control messages** ([`ClientToHost`], [`HostToClient`]) and the types they carry. They
//!   change only together with [`HOST_PROTOCOL_VERSION`]; `tests/schema_fingerprint.rs` fails when
//!   a wire type changes without a version bump.
//!
//! Messages are JSON documents ([`encode`], [`decode`]). The transport (`conn-web`'s `ipc`
//! module) frames them on a private Unix socket and passes shared-memory frame rings beside them
//! as `SCM_RIGHTS` descriptors. This crate holds no I/O and no `unsafe`.

#![forbid(unsafe_code)]

mod codec;
mod control;
mod ids;
mod input;
mod policy;
mod preamble;
mod snapshot;

pub use codec::{CodecError, MAX_MESSAGE_BYTES, decode, encode};
pub use control::{
    CdpOutcome, CdpRequest, ClientToHost, CloseReason, ContextMenuEntry, ContextMenuReply,
    ContextMenuRequest, CredentialField, CredentialSecret, CredentialTarget, Cursor, DialogKind,
    DialogReply, DialogRequest, DocumentBlob, DocumentCommitted, EditCommand, ExecuteJs,
    FaviconPng, FillCredential, FillCredentialOutcome, FrameRingAnnouncement, HiddenMode,
    HostToClient, INSPECT_COMMAND_ID, JsOutcome, LoadEvent, MAX_CREDENTIAL_SELECTOR_BYTES,
    MAX_CREDENTIAL_VALUE_BYTES, MAX_DOCUMENT_BLOB_BYTES, MAX_FAVICON_PNG_BYTES, MAX_FRAME_RATE,
    OpaqueBlob, PickerMode, PickerReply, PickerRequest, ProfileSelector, RejectReason, Role,
    ToolbarResponse,
};
pub use ids::{
    ControllerEpoch, DialogId, DocumentId, InputSeq, MenuId, PageId, PickerId, RequestId,
};
pub use input::{
    InputEnvelope, InputEvent, KeyPhase, Modifiers, MouseButton, PointerPhase, ReplayId,
};
pub use policy::{
    ConsoleAction, ConsoleLevel, ConsoleRule, DownloadPolicy, NetworkPolicy, NetworkRule,
    PagePolicy, PanelNetworkPolicy, PermissionKind, PermissionPolicy, PopupPolicy, RequestKind,
    RuleNetworkPolicy, ScriptOrigins, ScriptRunAt, ScriptTokenTemplate, ScriptWorld, UserScript,
    Verdict,
};
pub use preamble::{Hello, Preamble, ShutdownReason, negotiate};
pub use snapshot::{FrameGeometry, LoadingState, PageSnapshot};

/// Version of the control-message schema. Bump it with every change to a wire type, and update
/// the fingerprint pinned in `tests/schema_fingerprint.rs` in the same commit.
pub const HOST_PROTOCOL_VERSION: u32 = 9;
