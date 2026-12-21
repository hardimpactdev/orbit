//! Control messages exchanged after a matching `HELLO`.

use crate::ids::{ControllerEpoch, DialogId, DocumentId, MenuId, PageId, PickerId, RequestId};
use crate::input::InputEnvelope;
use crate::policy::{ConsoleLevel, PagePolicy, ScriptTokenTemplate, ScriptWorld};
use crate::snapshot::{FrameGeometry, PageSnapshot};
use serde::{Deserialize, Serialize};
use std::fmt;

/// How a client takes part in a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Drives the page: navigates, sends input, answers dialogs. One per page at a time.
    Controller,
    /// Watches snapshots and frames without changing the page.
    Observer,
}

/// Bytes only the host and the document they belong to understand, such as a document's bridge
/// credentials. Their `Debug` output never shows them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OpaqueBlob(pub Vec<u8>);

impl fmt::Debug for OpaqueBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OpaqueBlob(<{} bytes>)", self.0.len())
    }
}

/// Which browser profile (cookies, storage, cache) a page lives in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProfileSelector {
    /// The shared profile of ordinary Browser tabs.
    Shared,
    /// A named persistent profile of its own, such as a web panel's. Pages that name the same
    /// profile share it; no other page sees it.
    Persistent {
        /// The profile's name: 1 to 64 ASCII letters, digits, `-`, `_` or `.`.
        name: String,
    },
}

/// A message from Commander (or another client) to the host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientToHost {
    /// Creates a page. The host answers with [`HostToClient::Attached`] as its controller.
    CreatePage {
        /// Correlates the reply.
        request: RequestId,
        /// The first URL to load.
        url: String,
        /// The profile the page lives in for its whole life.
        profile: ProfileSelector,
        /// The page's policy from its first request.
        policy: PagePolicy,
        /// Initial frame width in device pixels.
        width: u32,
        /// Initial frame height in device pixels.
        height: u32,
        /// Device scale factor times 1000.
        scale_milli: u32,
    },
    /// Attaches to an existing page, which survives Commander restarts.
    Attach {
        /// Correlates the reply.
        request: RequestId,
        /// The page.
        page: PageId,
        /// The role asked for. Asking for control revokes the current controller.
        role: Role,
    },
    /// Stops receiving a page's snapshots and frames. A controller that detaches gives up control;
    /// the page itself lives on until [`ClientToHost::ClosePage`], [`ClientToHost::EvictPage`] or
    /// [`ClientToHost::ShutdownHost`].
    Detach {
        /// The page.
        page: PageId,
    },
    /// Closes a page, as when its tab closes.
    ClosePage {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
    },
    /// Discards a page at once to reclaim its memory, without running its unload handlers.
    EvictPage {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
    },
    /// Closes every page and stops the host. Every client gets `PageClosed` for its pages and then
    /// the preamble's `SHUTDOWN` with reason `host_exiting`.
    ShutdownHost {
        /// Correlates the request.
        request: RequestId,
    },
    /// Loads a URL.
    Navigate {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The URL.
        url: String,
    },
    /// Goes back, forward, reloads or stops.
    History {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// Steps through history: negative goes back, positive forward, zero reloads.
        delta: i32,
    },
    /// Replaces the page's whole policy.
    SetPolicy {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The new policy.
        policy: PagePolicy,
    },
    /// Hands one document a blob. The host drops it unless `document` is still the page's
    /// committed document at `expected_origin`, and forgets it when the document goes away.
    SetDocumentBlob {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The document the blob belongs to.
        document: DocumentId,
        /// The origin that document must have.
        expected_origin: String,
        /// The blob.
        blob: OpaqueBlob,
    },
    /// Runs JavaScript in one document, checked atomically (see [`ExecuteJs`]).
    ExecuteJs(ExecuteJs),
    /// Sequenced input.
    Input(InputEnvelope),
    /// Resizes the page. The host allocates a new frame ring and announces it.
    Resize {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// Frame width in device pixels.
        width: u32,
        /// Frame height in device pixels.
        height: u32,
        /// Device scale factor times 1000.
        scale_milli: u32,
    },
    /// Shows or hides the page (hidden pages stop painting).
    SetVisible {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// True to show.
        visible: bool,
    },
    /// Answers a dialog.
    DialogReply(DialogReply),
    /// Answers a picker.
    PickerReply(PickerReply),
    /// Answers a right-click menu.
    ContextMenuReply(ContextMenuReply),
    /// Opens DevTools for the page, optionally inspecting the element at a point. DevTools is a
    /// companion page the host renders offscreen like any other: the host announces it with
    /// [`HostToClient::DevToolsAttached`] (before its frame ring), and opening again reuses it.
    OpenDevTools {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The point to inspect, in view coordinates.
        inspect_at: Option<(f32, f32)>,
    },
    /// Closes DevTools for the page: its companion page closes (`PageClosed`).
    CloseDevTools {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
    },
    /// Sends one Chrome DevTools Protocol command to the page (see [`CdpRequest`]).
    Cdp(CdpRequest),
    /// Chooses which CDP event domains reach the controller as [`HostToClient::CdpEvent`].
    /// Replaces the previous choice; a new controller epoch starts with none.
    CdpSubscribe {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// Exact domain names, such as `Network` or `Runtime`.
        domains: Vec<String>,
    },
    /// Registers a document-start script that carries a fresh per-document token (see
    /// [`ScriptTokenTemplate`]). Registering an id again replaces it.
    RegisterScriptTemplate {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The template.
        template: ScriptTokenTemplate,
    },
    /// Removes a script template.
    UnregisterScriptTemplate {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The template's id.
        id: String,
    },
}

/// A Chrome DevTools Protocol command forwarded to a page's own DevTools target.
///
/// Emulation the controller sets (`Emulation.*` overrides) belongs to its controller epoch: when
/// control changes hands, the host clears it before the new controller's first command.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CdpRequest {
    /// Correlates [`HostToClient::CdpResult`].
    pub request: RequestId,
    /// The page.
    pub page: PageId,
    /// The sender's controller epoch.
    pub epoch: ControllerEpoch,
    /// The CDP method, such as `Emulation.setDeviceMetricsOverride`.
    pub method: String,
    /// The method's parameters (a JSON object).
    pub params: serde_json::Value,
}

/// The outcome of a [`CdpRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CdpOutcome {
    /// The command succeeded.
    Ok {
        /// The method's result (a JSON object).
        result: serde_json::Value,
    },
    /// The command failed.
    Error {
        /// The CDP error code.
        code: i64,
        /// The CDP error message.
        message: String,
    },
}

/// Why a page closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseReason {
    /// A controller closed it ([`ClientToHost::ClosePage`]).
    Closed,
    /// A controller evicted it ([`ClientToHost::EvictPage`]).
    Evicted,
    /// The host is shutting down ([`ClientToHost::ShutdownHost`]).
    HostShutdown,
    /// The page's renderer or the engine failed.
    Crashed,
}

/// JavaScript execution, checked atomically: in one host step, the host confirms that the
/// controller epoch is current, that `document` is the page's committed document, and that its
/// origin is `expected_origin`, and only then runs `source`. A navigation can never land between
/// the check and the run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecuteJs {
    /// Correlates [`HostToClient::JsResult`].
    pub request: RequestId,
    /// The page.
    pub page: PageId,
    /// The sender's controller epoch.
    pub epoch: ControllerEpoch,
    /// The document to run in.
    pub document: DocumentId,
    /// The origin that document must have.
    pub expected_origin: String,
    /// The world to run in.
    pub world: ScriptWorld,
    /// The script; its completion value is the result.
    pub source: String,
    /// How long the host waits for the result.
    pub timeout_ms: u32,
}

/// The outcome of [`ExecuteJs`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum JsOutcome {
    /// The script completed; `json` is its JSON-serialized completion value.
    Value {
        /// The value.
        json: String,
    },
    /// The script threw.
    Exception {
        /// The exception message.
        message: String,
    },
    /// The page's committed document is no longer the one asked for; nothing ran.
    DocumentChanged {
        /// The current document, if any.
        current: Option<DocumentId>,
    },
    /// The document's origin is not the expected one; nothing ran.
    OriginMismatch {
        /// The document's actual origin.
        actual: String,
    },
    /// The script did not finish in time.
    Timeout,
}

/// A new committed document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentCommitted {
    /// The page.
    pub page: PageId,
    /// The new document.
    pub document: DocumentId,
    /// Its URL.
    pub url: String,
    /// Its serialized origin.
    pub origin: String,
}

/// A dialog the page opened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogRequest {
    /// The dialog.
    pub id: DialogId,
    /// The page.
    pub page: PageId,
    /// The document that opened it.
    pub document: DocumentId,
    /// That document's origin.
    pub origin: String,
    /// What kind of dialog.
    pub kind: DialogKind,
}

/// The kind of a JavaScript dialog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DialogKind {
    /// `alert()`.
    Alert {
        /// The message.
        message: String,
    },
    /// `confirm()`.
    Confirm {
        /// The message.
        message: String,
    },
    /// `prompt()`.
    Prompt {
        /// The message.
        message: String,
        /// The default text.
        default_text: String,
    },
    /// A `beforeunload` prompt.
    BeforeUnload {
        /// True when the page is reloading rather than leaving.
        is_reload: bool,
    },
}

/// The controller's answer to a dialog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogReply {
    /// The dialog.
    pub id: DialogId,
    /// The sender's controller epoch.
    pub epoch: ControllerEpoch,
    /// True for OK, false for Cancel.
    pub accept: bool,
    /// Text for a prompt.
    pub text: Option<String>,
}

/// A file or folder picker the page opened.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickerRequest {
    /// The picker.
    pub id: PickerId,
    /// The page.
    pub page: PageId,
    /// What may be picked.
    pub mode: PickerMode,
    /// Accepted MIME types or extensions.
    pub accept_types: Vec<String>,
    /// Suggested name for a save picker.
    pub default_name: Option<String>,
}

/// What a picker picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickerMode {
    /// One file.
    Open,
    /// One or more files.
    OpenMultiple,
    /// One folder.
    OpenFolder,
    /// A save destination.
    Save,
}

/// The controller's answer to a picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickerReply {
    /// The picker.
    pub id: PickerId,
    /// The sender's controller epoch.
    pub epoch: ControllerEpoch,
    /// The picked paths; empty when cancelled.
    pub paths: Vec<String>,
}

/// The command id of the menu's "Inspect" row. Choosing it opens (or reuses) the page's DevTools
/// companion and reveals the node under the menu's point in its Elements panel.
pub const INSPECT_COMMAND_ID: i32 = 26_500;

/// One row of a right-click menu.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextMenuEntry {
    /// A command.
    Item {
        /// What [`ContextMenuReply::command`] names to run it.
        command_id: i32,
        /// Its label, mnemonics removed.
        label: String,
        /// Whether it can be chosen.
        enabled: bool,
        /// `Some` for check and radio items.
        checked: Option<bool>,
        /// Nesting level: 0 at the top, 1 inside a submenu.
        depth: u8,
    },
    /// The name of a submenu, shown above its items.
    Heading {
        /// The label.
        label: String,
        /// Nesting level.
        depth: u8,
    },
    /// A separator.
    Separator,
}

/// A right-click menu the page opened. The page's engine waits for exactly one answer; the host
/// cancels it itself when control changes hands, the document changes or the page closes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextMenuRequest {
    /// The menu.
    pub id: MenuId,
    /// The page.
    pub page: PageId,
    /// The document it opened in.
    pub document: DocumentId,
    /// The controller epoch it was offered to; only that epoch can answer it.
    pub epoch: ControllerEpoch,
    /// Where the right-click landed, in view coordinates (logical points).
    pub x: f32,
    /// Where the right-click landed, in view coordinates (logical points).
    pub y: f32,
    /// The rows to show.
    pub entries: Vec<ContextMenuEntry>,
}

/// The controller's answer to a menu.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextMenuReply {
    /// The menu.
    pub id: MenuId,
    /// The sender's controller epoch.
    pub epoch: ControllerEpoch,
    /// The enabled command to run, or `None` to cancel.
    pub command: Option<i32>,
}

/// A frame ring for a page. Exactly one `SCM_RIGHTS` descriptor, the ring's shared-memory
/// object, travels with this message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRingAnnouncement {
    /// The page.
    pub page: PageId,
    /// The ring's geometry; its generation must match the ring's header.
    pub geometry: FrameGeometry,
}

/// Why the host refused a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// The page does not exist.
    UnknownPage,
    /// The command carried an old controller epoch.
    StaleEpoch,
    /// An observer sent a command only the controller may send.
    NotController,
    /// The input sequence number was not above the last applied.
    OutOfOrderInput,
    /// The command's arguments were invalid.
    InvalidArgument,
    /// The command carried the current controller epoch from a connection that does not hold it.
    WrongConnection,
    /// The page has no controller (its controller detached or disconnected).
    NoController,
    /// The dialog or picker was already answered or dismissed, or never existed.
    StaleReply,
    /// The named document is not the page's committed document at the expected origin.
    DocumentMismatch,
    /// The engine refused or failed the command.
    BackendFailed,
}

/// A message from the host to a client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostToClient {
    /// The client is attached to a page in a role.
    Attached {
        /// The request this answers.
        request: RequestId,
        /// The role granted.
        role: Role,
        /// The controller epoch granted, for a controller.
        epoch: Option<ControllerEpoch>,
        /// The page's state.
        snapshot: PageSnapshot,
    },
    /// Another client took control; this one is now an observer of the page.
    ControlRevoked {
        /// The page.
        page: PageId,
        /// The new controller's epoch.
        epoch: ControllerEpoch,
    },
    /// The page changed.
    Snapshot(PageSnapshot),
    /// A new document committed.
    DocumentCommitted(DocumentCommitted),
    /// A new frame ring (one descriptor attached).
    FrameRing(FrameRingAnnouncement),
    /// The result of [`ClientToHost::ExecuteJs`].
    JsResult {
        /// The request this answers.
        request: RequestId,
        /// The outcome.
        outcome: JsOutcome,
    },
    /// The host applied input up to and including `seq`.
    InputAck {
        /// The page.
        page: PageId,
        /// The last applied sequence number.
        seq: crate::ids::InputSeq,
    },
    /// A console message that passed the page's console rules.
    Console {
        /// The page.
        page: PageId,
        /// The document that logged it.
        document: DocumentId,
        /// Its level.
        level: ConsoleLevel,
        /// Its text, absent when the matching rule redacts it.
        message: Option<String>,
    },
    /// The page opened a dialog.
    Dialog(DialogRequest),
    /// The page opened a picker.
    Picker(PickerRequest),
    /// The page asked to open a new tab (popup policy `request_tab`).
    NewTabRequested {
        /// The page.
        page: PageId,
        /// The URL.
        url: String,
    },
    /// A command was refused.
    Rejected {
        /// The command's request id, if it carried one.
        request: Option<RequestId>,
        /// The command's page, if it named one.
        page: Option<PageId>,
        /// Why.
        reason: RejectReason,
    },
    /// The page opened a right-click menu.
    ContextMenu(ContextMenuRequest),
    /// A menu closed without the controller's answer (control changed hands, the document changed,
    /// the page closed, or the engine dismissed it); a later reply to it is refused as stale.
    ContextMenuClosed {
        /// The page.
        page: PageId,
        /// The menu.
        id: MenuId,
    },
    /// The page's DevTools companion page exists and this controller drives it with the parent
    /// page's epoch; its frame ring follows. Sent to the parent's controller on every open.
    DevToolsAttached {
        /// The inspected page.
        parent: PageId,
        /// The parent's controller epoch, which is the companion's too.
        epoch: ControllerEpoch,
        /// The companion page's state.
        snapshot: PageSnapshot,
    },
    /// The page closed.
    PageClosed {
        /// The page.
        page: PageId,
        /// Why.
        reason: CloseReason,
    },
    /// The result of [`ClientToHost::Cdp`].
    CdpResult {
        /// The request this answers.
        request: RequestId,
        /// The page.
        page: PageId,
        /// The outcome.
        outcome: CdpOutcome,
    },
    /// A CDP event of a domain the controller subscribed to.
    CdpEvent {
        /// The page.
        page: PageId,
        /// The event's method, such as `Network.requestWillBeSent`.
        method: String,
        /// Its parameters.
        params: serde_json::Value,
    },
    /// The token a [`ScriptTokenTemplate`] received in one document. Only the controller gets it;
    /// the host forgets it when the next document commits.
    DocumentToken {
        /// The page.
        page: PageId,
        /// The document the token lives in.
        document: DocumentId,
        /// The template's id.
        template: String,
        /// The token, exactly as substituted for the placeholder.
        token: OpaqueBlob,
    },
}
