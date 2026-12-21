//! Control messages exchanged after a matching `HELLO`.

use crate::ids::{
    ControllerEpoch, DialogId, DocumentId, InputSeq, MenuId, PageId, PickerId, RequestId,
};
use crate::input::{InputEnvelope, ReplayId};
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

/// The highest frame rate [`ClientToHost::SetFrameRate`] accepts.
pub const MAX_FRAME_RATE: u32 = 120;

/// The most bytes a [`ClientToHost::SetDocumentBlob`] blob may hold. The host refuses a larger
/// one and keeps the document's previous blob.
pub const MAX_DOCUMENT_BLOB_BYTES: usize = 65_536;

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
    /// A profile of the page's own, kept in memory only: no other page shares its cookies,
    /// storage or cache, nothing of it reaches disk, and it ends when the page closes. Each
    /// `CreatePage` with it makes a new one.
    Ephemeral,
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
    /// Hands one document a blob of at most [`MAX_DOCUMENT_BLOB_BYTES`]. The host drops it unless
    /// `document` is still the page's committed document at `expected_origin`, keeps it in memory
    /// only, and forgets it when the document goes away. A controller that attaches later gets it
    /// back in [`HostToClient::Attached`].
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
        /// What hiding does to the page. Applied before the visibility, so it also switches a
        /// page that is already hidden.
        #[serde(default)]
        hidden_mode: HiddenMode,
    },
    /// Sets the most frames per second the page paints, `1..=`[`MAX_FRAME_RATE`]. A page hidden with
    /// [`HiddenMode::KeepRunning`] paints at the lowest rate and takes this one when shown.
    SetFrameRate {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// Frames per second.
        frames_per_second: u32,
    },
    /// Holds the main frame to one origin: every main-frame navigation and redirect off it is
    /// cancelled before it commits (a user's click on such a link becomes a new-tab request when
    /// the popup policy allows one). `None` lifts the hold. Subframes and subresources follow the
    /// page's network policy.
    SetNavigationOrigin {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The serialized origin (`scheme://host[:port]`), or `None`.
        origin: Option<String>,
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
    /// Writes one credential into one document, checked and inserted atomically in its renderer
    /// (see [`FillCredential`]).
    FillCredential(FillCredential),
    /// Runs a standard edit command in the page's focused frame (or its main frame). While the
    /// page is credential-locked the host refuses [`EditCommand::Copy`] and [`EditCommand::Cut`]
    /// (`CredentialLocked`), which could move a filled credential to the clipboard.
    EditCommand {
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The command.
        command: EditCommand,
        /// The command's position in the controller's input sequence, which it shares with
        /// [`ClientToHost::Input`].
        seq: InputSeq,
        /// Set when a new controller replays the command during a handover (see [`ReplayId`]).
        #[serde(default)]
        replay_id: Option<ReplayId>,
    },
    /// Seals the controller's input at `through`: the host refuses every later `Input`,
    /// `EditCommand` and `Cdp` of this epoch with [`RejectReason::InputSealed`], waits until every
    /// input up to `through` and every direct CDP command of the epoch has reached the renderers
    /// it targets, and answers [`HostToClient::InputSealed`]. `through` must not be above the
    /// last applied input. A failed barrier answers `Rejected` and leaves the epoch sealed.
    SealInput {
        /// Correlates the reply.
        request: RequestId,
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The last input the barrier covers.
        through: InputSeq,
    },
    /// Makes this connection read-only, or lifts that. A read-only connection may only observe:
    /// the host refuses `CreatePage`, `ShutdownHost`, controller attaches and every page mutation
    /// with [`RejectReason::NotController`].
    SetConnectionReadOnly {
        /// Correlates the reply.
        request: RequestId,
        /// True for read-only.
        read_only: bool,
    },
    /// Forgets the replay ids recorded for one handover of a page: no later input with that
    /// handover's nonce is deduplicated.
    FinalizeHandoverReplay {
        /// Correlates the reply.
        request: RequestId,
        /// The page.
        page: PageId,
        /// The sender's controller epoch.
        epoch: ControllerEpoch,
        /// The handover.
        handover_nonce: u64,
    },
}

/// A standard edit command ([`ClientToHost::EditCommand`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditCommand {
    /// Copies the selection.
    Copy,
    /// Cuts the selection.
    Cut,
    /// Pastes the clipboard.
    Paste,
    /// Selects everything.
    SelectAll,
    /// Undoes the last edit.
    Undo,
    /// Redoes the last undone edit.
    Redo,
}

impl EditCommand {
    /// Whether the command could expose a credential-locked document's contents.
    #[must_use]
    pub fn exposes_selection(self) -> bool {
        matches!(self, Self::Copy | Self::Cut)
    }
}

/// The largest favicon [`HostToClient::Favicon`] carries, in PNG bytes.
pub const MAX_FAVICON_PNG_BYTES: usize = 64 * 1024;

/// A page's favicon as PNG bytes: 1 to [`MAX_FAVICON_PNG_BYTES`] bytes, checked when made and
/// when decoded.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<u8>", into = "Vec<u8>")]
pub struct FaviconPng(Vec<u8>);

impl FaviconPng {
    /// Wraps `png`, or `None` when it is empty or larger than [`MAX_FAVICON_PNG_BYTES`].
    #[must_use]
    pub fn new(png: Vec<u8>) -> Option<Self> {
        (1..=MAX_FAVICON_PNG_BYTES)
            .contains(&png.len())
            .then_some(Self(png))
    }

    /// The PNG bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The PNG bytes, owned.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl TryFrom<Vec<u8>> for FaviconPng {
    type Error = String;

    fn try_from(png: Vec<u8>) -> Result<Self, Self::Error> {
        let len = png.len();
        Self::new(png).ok_or_else(|| {
            format!("a favicon holds 1 to {MAX_FAVICON_PNG_BYTES} PNG bytes, not {len}")
        })
    }
}

impl From<FaviconPng> for Vec<u8> {
    fn from(png: FaviconPng) -> Self {
        png.0
    }
}

impl fmt::Debug for FaviconPng {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FaviconPng(<{} bytes>)", self.0.len())
    }
}

/// What hiding a page does to it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HiddenMode {
    /// An ordinary background tab: Chromium is told the page is hidden, stops painting and
    /// throttles its timers. Audio is muted.
    #[default]
    Suspend,
    /// An open web panel out of sight: the page keeps running as when shown, while painting drops
    /// to the lowest rate, audio is muted and the page loses keyboard focus.
    KeepRunning,
}

/// The mouse cursor a page asks for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cursor {
    /// The arrow.
    #[default]
    Default,
    /// A pointing hand.
    Pointer,
    /// An I-beam.
    Text,
    /// A crosshair.
    Crosshair,
    /// Move.
    Move,
    /// Busy.
    Wait,
    /// Not allowed.
    NotAllowed,
    /// An open hand.
    Grab,
    /// A closed hand.
    Grabbing,
    /// East-west resize.
    ResizeEw,
    /// North-south resize.
    ResizeNs,
    /// North-east/south-west resize.
    ResizeNesw,
    /// North-west/south-east resize.
    ResizeNwse,
    /// Column resize.
    ResizeCol,
    /// Row resize.
    ResizeRow,
    /// Vertical I-beam.
    VerticalText,
    /// Context menu.
    ContextMenu,
    /// Alias.
    Alias,
    /// Copy.
    Copy,
}

/// A document's blob, as the host holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentBlob {
    /// The document it belongs to: the page's committed document.
    pub document: DocumentId,
    /// The blob.
    pub blob: OpaqueBlob,
}

/// A response that may carry the Laravel Toolbar's data (`x-toolbar`, `x-toolbar-summary`). The
/// host reports every fetch/XHR response that carries either header and every main-frame
/// document response, with or without them: a document without them clears what an earlier one
/// showed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolbarResponse {
    /// The page.
    pub page: PageId,
    /// True for the main frame's document; otherwise a fetch or XHR.
    pub document: bool,
    /// The request method.
    pub method: String,
    /// The request URL.
    pub url: String,
    /// The `x-toolbar` header.
    pub full: Option<String>,
    /// The `x-toolbar-summary` header.
    pub summary: Option<String>,
}

/// A load milestone of a page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoadEvent {
    /// The main frame started a new document; its scripts have not run yet.
    Start {
        /// The page.
        page: PageId,
        /// The document's URL.
        url: String,
    },
    /// The main frame finished loading.
    End {
        /// The page.
        page: PageId,
        /// The URL.
        url: String,
        /// The HTTP status code (0 for a non-HTTP load).
        status: i32,
    },
    /// A frame's navigation failed, before or after it committed. Cancelled or replaced
    /// navigations (`ERR_ABORTED`, -3) and subframes are reported too.
    Error {
        /// The page.
        page: PageId,
        /// The URL that failed.
        url: String,
        /// Chromium's net error code.
        code: i32,
        /// Chromium's error text.
        text: String,
        /// Whether it was the main frame.
        main_frame: bool,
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

/// The longest CSS selector [`CredentialTarget::Selector`] may hold, in bytes.
pub const MAX_CREDENTIAL_SELECTOR_BYTES: usize = 1024;

/// The longest credential [`FillCredential::value`] may hold, in bytes.
pub const MAX_CREDENTIAL_VALUE_BYTES: usize = 4096;

/// A credential on its way into a document. Its `Debug` output never shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CredentialSecret(String);

impl CredentialSecret {
    /// Wraps `value`.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The credential itself. Hand it only to the renderer that inserts it; never log it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether the host accepts it: 1 to [`MAX_CREDENTIAL_VALUE_BYTES`] bytes and no NUL.
    #[must_use]
    pub fn is_acceptable(&self) -> bool {
        (1..=MAX_CREDENTIAL_VALUE_BYTES).contains(&self.0.len()) && !self.0.contains('\0')
    }
}

impl fmt::Debug for CredentialSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Which credential [`FillCredential`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialField {
    /// A user name or email address. Never locks the document.
    Username,
    /// A password: only an `<input type="password">` takes it.
    Password,
    /// A one-time code.
    Otp,
}

/// Which input [`FillCredential`] writes into.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialTarget {
    /// The main document's first match of this CSS selector (at most
    /// [`MAX_CREDENTIAL_SELECTOR_BYTES`]); shadow roots are not searched and nothing else is
    /// tried.
    Selector(String),
    /// The one visible, editable input of the field's kind in the main document or its open
    /// shadow roots. With `prefer_focused`, the focused input wins when it qualifies. Several
    /// equally good inputs are `FieldNotFound`: the host never falls back to the first one.
    Auto {
        /// Prefer the focused input.
        prefer_focused: bool,
    },
}

/// Credential insertion, checked atomically: the host confirms the controller epoch, that
/// `document` is the page's committed document and that its origin is `expected_origin` (an
/// `http` or `https` origin), and the renderer confirms the same document, its URL origin and its
/// own security origin, finds and checks the input, and inserts `value`, all in one task.
///
/// With `lock_document` and any field but [`CredentialField::Username`], the host locks the
/// document before `value` leaves it: it closes DevTools, ends the page's debugging and network
/// capture, cancels pending scripts and CDP commands, and from then on refuses scripts, DevTools,
/// cross-page CDP and raw console output for the page until a new top-level document commits.
/// The lock is released early only when the fill fails before anything was written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillCredential {
    /// Correlates [`HostToClient::FillCredentialResult`].
    pub req_id: RequestId,
    /// The page.
    pub page: PageId,
    /// The sender's controller epoch.
    pub epoch: ControllerEpoch,
    /// The document to fill.
    pub document: DocumentId,
    /// The origin that document must have.
    pub expected_origin: String,
    /// Which credential.
    pub field: CredentialField,
    /// Which input.
    pub target: CredentialTarget,
    /// The credential.
    pub value: CredentialSecret,
    /// Lock the document (ignored for [`CredentialField::Username`]).
    pub lock_document: bool,
}

/// The outcome of [`FillCredential`]. It never carries a script exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum FillCredentialOutcome {
    /// The input holds the credential.
    Filled {
        /// Whether the document is now credential-locked.
        locked: bool,
    },
    /// Another fill of the page is still in progress; nothing happened.
    Busy,
    /// The document is no longer the page's committed document; nothing was written.
    DocumentChanged,
    /// The document's origin is not the expected one; nothing was written.
    OriginMismatch,
    /// No input matched the target; nothing was written.
    FieldNotFound,
    /// The input cannot take this field (wrong type, hidden, disabled or read-only); nothing
    /// was written.
    IncompatibleField,
    /// Writing failed part way; the document stays locked if the fill locked it.
    InsertFailed,
    /// The renderer did not answer in time; the document stays locked if the fill locked it.
    TimedOut,
    /// The host refused the fill.
    Rejected {
        /// Why.
        reason: RejectReason,
    },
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
    /// The page's document is credential-locked and the command could expose it.
    CredentialLocked,
    /// The controller sealed its input for this epoch ([`ClientToHost::SealInput`]).
    InputSealed,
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
        /// For a controller only: the blob the committed document holds, so a controller that
        /// reattaches recovers it. Never sent to an observer, never in a snapshot.
        document_blob: Option<DocumentBlob>,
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
        seq: InputSeq,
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
    /// The cursor the page asks for changed. Also sent once on every attach.
    CursorChanged {
        /// The page.
        page: PageId,
        /// The cursor.
        cursor: Cursor,
    },
    /// A document or fetch/XHR response that may carry Laravel Toolbar data. Controller only.
    ToolbarResponse(ToolbarResponse),
    /// A load milestone.
    Load(LoadEvent),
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
    /// The result of [`ClientToHost::FillCredential`].
    FillCredentialResult {
        /// The request this answers.
        req_id: RequestId,
        /// The page.
        page: PageId,
        /// The outcome.
        outcome: FillCredentialOutcome,
    },
    /// The committed document's favicon. The host reports an icon only for the document that
    /// declared it, while it is still the page's committed document and not credential-locked.
    Favicon {
        /// The page.
        page: PageId,
        /// The URL of the document that declared it.
        url: String,
        /// The icon.
        png: FaviconPng,
    },
    /// The answer to [`ClientToHost::SealInput`]: every input up to `through` and every direct
    /// CDP command of the epoch reached its renderer; the epoch stays sealed.
    InputSealed {
        /// The request this answers.
        request: RequestId,
        /// The page.
        page: PageId,
        /// The sealed epoch.
        epoch: ControllerEpoch,
        /// The last input the barrier covers.
        through: InputSeq,
    },
    /// One sequenced input or edit command was refused; the host's last applied input stays
    /// where it was.
    InputRejected {
        /// The page.
        page: PageId,
        /// The epoch the input carried.
        epoch: ControllerEpoch,
        /// The refused input's sequence number.
        seq: InputSeq,
        /// Why.
        reason: RejectReason,
        /// What failed, for logs.
        detail: String,
    },
    /// The answer to [`ClientToHost::SetConnectionReadOnly`].
    ConnectionReadOnlySet {
        /// The request this answers.
        request: RequestId,
        /// The connection's mode now.
        read_only: bool,
    },
    /// The answer to [`ClientToHost::FinalizeHandoverReplay`].
    HandoverReplayFinalized {
        /// The request this answers.
        request: RequestId,
        /// The page.
        page: PageId,
        /// The finalized handover.
        handover_nonce: u64,
    },
}
