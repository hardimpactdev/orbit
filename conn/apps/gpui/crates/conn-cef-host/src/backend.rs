//! The engine behind the Page Registry.
//!
//! [`PageBackend`] is everything the registry needs from a browser engine. The registry owns
//! identity, control and security state (page ids, document ids, controller epochs, input order,
//! per-document blobs and tokens, pending dialogs and pickers); the backend only renders pages and
//! reports what they do. Every call reaches the backend after the registry has checked the
//! sender's connection, role and epoch, so a backend never sees a refused command.
//!
//! Two backends exist: [`crate::stub::StubBackend`], a deterministic one for the offline
//! multi-process proof, and `crate::cef::CefBackend`, Chromium itself.
//!
//! - **Documents.** The registry arms each page's *next* main-frame document before it exists
//!   ([`PageBackend::arm_document`]): its [`DocumentId`] and its document-start scripts, tokens
//!   already substituted. The backend injects them before the document's first script and
//!   reports, in [`BackendEvent::DocumentCommitted`], which armed document it was and which
//!   scripts ran. The registry then names the commit with [`PageBackend::bind_document`].
//! - **Requests.** `ExecuteJs` and CDP commands carry a [`Ticket`]. A backend answers at once
//!   (`Some`) or later with [`BackendEvent::JsCompleted`] / [`BackendEvent::CdpCompleted`], so
//!   the registry loop never blocks on a renderer.
//! - **DevTools.** A page's DevTools is a *companion* page of its own ([`PageBackend::open_devtools`]):
//!   an offscreen frontend linked to the page in process, painting into its own frame ring and
//!   taking input like any page, and closed with [`PageBackend::close_page`]. It never opens a
//!   native window or a debugging port. [`PageBackend::inspect`] reveals the node under a point.
//! - **Menus.** A right-click menu is held by the backend ([`BackendEvent::ContextMenuOpened`])
//!   until the registry answers it exactly once ([`PageBackend::answer_context_menu`]); the
//!   backend never runs Inspect from a menu itself.
//! - **Credential lock.** Before a locking `FillCredential` reaches the renderer, the registry
//!   asks the backend to seal the page ([`PageBackend::begin_credential_lock`]): end every
//!   debugging and capture channel the page's CDP session holds and drop every script or CDP
//!   step still queued for it, confirmed asynchronously with
//!   [`BackendEvent::CredentialLockReady`]. Only then does it send
//!   [`PageBackend::fill_credential`]. The backend also stops reporting the page's CDP events
//!   (but for `Page.domContentEventFired` and `Page.loadEventFired`) until
//!   [`PageBackend::end_credential_lock`], and never reports one from before a lock change after
//!   it.
//! - **Input seal.** [`PageBackend::seal_barrier`] confirms that every input the backend took
//!   for a page since its last barrier reached the renderer it targeted: every sequenced CDP
//!   input command was answered, and every frame keyboard, pointer or edit input reached (a
//!   focused cross-process iframe included) answered a fence sent after it. It answers at once
//!   or later with [`BackendEvent::SealBarrierDone`], within the timeout it is given.

pub use conn_web::host_page::RendererTermination;
use conn_web_proto::{
    CdpOutcome, CloseReason, ConsoleLevel, ContextMenuEntry, CredentialField, CredentialSecret,
    CredentialTarget, Cursor, DialogId, DialogKind, DocumentId, EditCommand, FaviconPng,
    HiddenMode, InputEvent, JsOutcome, LoadEvent, LoadingState, MenuId, OpaqueBlob, PageId,
    PagePolicy, PickerId, PickerMode, ProfileSelector, ScriptWorld, ToolbarResponse,
};
use thiserror::Error;

/// A failed engine call. The registry answers the command with `Rejected { BackendFailed }`.
#[derive(Debug, Error)]
#[error("backend: {0}")]
pub struct BackendError(pub String);

/// Correlates a deferred `ExecuteJs` or CDP answer with its request. Unique within one host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(pub u64);

/// One document-start script of an armed document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmedScript {
    /// The template id.
    pub id: String,
    /// The source with its token substituted.
    pub source: String,
    /// The world it runs in.
    pub world: ScriptWorld,
    /// The documents it runs in ([`conn_web::host_page::script_matches`]).
    pub origins: conn_web_proto::ScriptOrigins,
    /// Whether it runs in subframes too.
    pub all_frames: bool,
}

/// What a renderer reported for one credential fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillReport {
    /// Written and read back.
    Filled,
    /// The document is not the one named; nothing was written.
    DocumentChanged,
    /// The URL or security origin is not the one named; nothing was written.
    OriginMismatch,
    /// No input matched; nothing was written.
    FieldNotFound,
    /// The input cannot take the field; nothing was written.
    IncompatibleField,
    /// Writing failed part way, or the document lock could not be set.
    InsertFailed,
    /// No answer in time.
    TimedOut,
}

impl FillReport {
    /// Whether the fill failed before the credential left the host: only then may a provisional
    /// lock be released.
    #[must_use]
    pub fn before_exposure(self) -> bool {
        matches!(
            self,
            Self::DocumentChanged
                | Self::OriginMismatch
                | Self::FieldNotFound
                | Self::IncompatibleField
        )
    }
}

/// One credential fill, as the registry accepted it.
#[derive(Clone, Copy, Debug)]
pub struct FillSpec<'a> {
    /// The page.
    pub page: PageId,
    /// The document the registry checked.
    pub document: DocumentId,
    /// Its origin (an `http` or `https` origin).
    pub origin: &'a str,
    /// Which credential.
    pub field: CredentialField,
    /// Which input.
    pub target: &'a CredentialTarget,
    /// The credential. Never log it.
    pub value: &'a CredentialSecret,
    /// Make the page's `__t3codeCredentialLocked` a fixed `true` before writing.
    pub lock: bool,
}

/// Everything a backend needs to create a page.
#[derive(Clone, Copy, Debug)]
pub struct PageSpec<'a> {
    /// The first URL to load.
    pub url: &'a str,
    /// The profile the page lives in.
    pub profile: &'a ProfileSelector,
    /// The page's policy.
    pub policy: &'a PagePolicy,
    /// Frame width in device pixels.
    pub width: u32,
    /// Frame height in device pixels.
    pub height: u32,
    /// Device scale factor times 1000.
    pub scale_milli: u32,
}

/// Something a page did, reported by [`PageBackend::poll_events`].
#[derive(Clone, Debug, PartialEq)]
pub enum BackendEvent {
    /// A new main-frame document committed, its document-start scripts already run.
    DocumentCommitted {
        /// The page.
        page: PageId,
        /// The backend's key for this commit, echoed in [`PageBackend::bind_document`].
        commit: u64,
        /// The armed document it claimed, if any; with none the registry mints a fresh id.
        armed: Option<DocumentId>,
        /// Ids of the armed scripts that ran in it.
        injected: Vec<String>,
        /// The document's URL.
        url: String,
        /// Its serialized origin.
        origin: String,
        /// Whether history can go back.
        can_go_back: bool,
        /// Whether history can go forward.
        can_go_forward: bool,
    },
    /// The title changed.
    TitleChanged {
        /// The page.
        page: PageId,
        /// The new title.
        title: String,
    },
    /// Load progress changed.
    LoadingChanged {
        /// The page.
        page: PageId,
        /// The new state.
        loading: LoadingState,
    },
    /// The page opened a JavaScript dialog; the backend answers it through
    /// [`PageBackend::answer_dialog`].
    DialogOpened {
        /// The page.
        page: PageId,
        /// The backend's id for it.
        dialog: DialogId,
        /// What kind.
        kind: DialogKind,
    },
    /// The engine dismissed an open dialog itself (a navigation, say): it was never answered and
    /// can no longer be. The registry forgets it, so a late reply is refused as stale.
    DialogDismissed {
        /// The page.
        page: PageId,
        /// The dialog.
        dialog: DialogId,
    },
    /// The page opened a file or folder picker, or a download asks where to save
    /// ([`PickerMode::Save`]); the backend answers it through [`PageBackend::answer_picker`].
    PickerOpened {
        /// The page.
        page: PageId,
        /// The backend's id for it.
        picker: PickerId,
        /// What may be picked.
        mode: PickerMode,
        /// Accepted MIME types or extensions.
        accept_types: Vec<String>,
        /// Suggested name for a save picker.
        default_name: Option<String>,
    },
    /// The page opened a right-click menu; the backend holds it until
    /// [`PageBackend::answer_context_menu`] answers it.
    ContextMenuOpened {
        /// The page.
        page: PageId,
        /// The backend's id for it.
        menu: MenuId,
        /// Where the right-click landed, in view coordinates.
        x: f32,
        /// Where the right-click landed, in view coordinates.
        y: f32,
        /// The rows to show.
        entries: Vec<ContextMenuEntry>,
    },
    /// The engine dismissed a held menu itself; it can no longer be answered.
    ContextMenuDismissed {
        /// The page.
        page: PageId,
        /// The menu.
        menu: MenuId,
    },
    /// A console message, before the page's console rules.
    Console {
        /// The page.
        page: PageId,
        /// Its level.
        level: ConsoleLevel,
        /// Its text.
        message: String,
    },
    /// A CDP event from the page's DevTools target.
    CdpEvent {
        /// The page.
        page: PageId,
        /// The event's method.
        method: String,
        /// Its parameters.
        params: serde_json::Value,
    },
    /// The page asked for a new tab.
    NewTabRequested {
        /// The page.
        page: PageId,
        /// The URL.
        url: String,
    },
    /// The cursor the page asks for changed. The backend reports changes only.
    CursorChanged {
        /// The page.
        page: PageId,
        /// The new cursor.
        cursor: Cursor,
    },
    /// A document or fetch/XHR response that may carry Laravel Toolbar data.
    ToolbarResponse(ToolbarResponse),
    /// A load milestone (main-frame start and end, any frame's failure).
    Load(LoadEvent),
    /// The favicon `document` declared, fetched while it was still the page's document. The
    /// registry forwards it only while `document` is the committed, unlocked document.
    Favicon {
        /// The page.
        page: PageId,
        /// The document that declared the icon.
        document: DocumentId,
        /// That document's URL when it declared the icon.
        url: String,
        /// The icon.
        png: FaviconPng,
    },
    /// The main frame's address changed within `document` (a `#/...` route, `history.pushState`),
    /// or before the next document committed. The registry takes it only for its committed,
    /// unlocked document and the same origin, and never changes the document for it.
    AddressChanged {
        /// The page.
        page: PageId,
        /// The document the address was shown in.
        document: DocumentId,
        /// The address.
        url: String,
        /// Whether history can go back.
        can_go_back: bool,
        /// Whether history can go forward.
        can_go_forward: bool,
    },
    /// The page's renderer died; the registry closes the page.
    Crashed {
        /// The page.
        page: PageId,
        /// How it ended, when the engine says.
        status: Option<RendererTermination>,
    },
    /// A deferred `ExecuteJs` finished.
    JsCompleted {
        /// The request's ticket.
        ticket: Ticket,
        /// Its outcome.
        outcome: JsOutcome,
    },
    /// A deferred CDP command finished.
    CdpCompleted {
        /// The request's ticket.
        ticket: Ticket,
        /// Its outcome.
        outcome: CdpOutcome,
    },
    /// The page's teardown for the credential lock `ticket` finished: `sealed` when every
    /// debugging and capture channel is confirmed off, `false` on any error or timeout.
    CredentialLockReady {
        /// The page.
        page: PageId,
        /// The fill that asked for the lock.
        ticket: Ticket,
        /// Whether the page is sealed.
        sealed: bool,
    },
    /// The answer to [`PageBackend::seal_barrier`].
    SealBarrierDone {
        /// The barrier's ticket.
        ticket: Ticket,
        /// `Err` with what failed or timed out.
        outcome: Result<(), String>,
    },
    /// A credential fill finished.
    FillCompleted {
        /// The request's ticket.
        ticket: Ticket,
        /// What the renderer reported.
        report: FillReport,
    },
}

/// A browser engine as the Page Registry drives it.
pub trait PageBackend {
    /// Creates a page and starts loading `spec.url`.
    ///
    /// # Errors
    ///
    /// The engine's refusal; the registry then forgets the page.
    fn create_page(&mut self, page: PageId, spec: PageSpec<'_>) -> Result<(), BackendError>;

    /// Destroys a page. `Evicted` and `HostShutdown` skip unload handlers.
    fn close_page(&mut self, page: PageId, reason: CloseReason);

    /// Loads `url` in the main frame.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn navigate(&mut self, page: PageId, url: &str) -> Result<(), BackendError>;

    /// Steps through history: negative goes back, positive forward, zero reloads.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn history(&mut self, page: PageId, delta: i32) -> Result<(), BackendError>;

    /// Replaces the page's policy.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn set_policy(&mut self, page: PageId, policy: &PagePolicy) -> Result<(), BackendError>;

    /// Runs a standard edit command in the page's focused frame (or its main frame). The
    /// registry has already refused one a credential lock forbids.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn edit_command(&mut self, page: PageId, command: EditCommand) -> Result<(), BackendError>;

    /// Delivers one input event, already ordered and deduplicated by the registry.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn input(&mut self, page: PageId, event: &InputEvent) -> Result<(), BackendError>;

    /// Resizes the page's view.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn resize(
        &mut self,
        page: PageId,
        width: u32,
        height: u32,
        scale_milli: u32,
    ) -> Result<(), BackendError>;

    /// Sets what hiding does to the page, then shows or hides it, so a page that is already hidden
    /// switches mode. A page shown again after hiding with [`HiddenMode::KeepRunning`] paints at
    /// its own frame rate again.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn set_visible(
        &mut self,
        page: PageId,
        visible: bool,
        mode: HiddenMode,
    ) -> Result<(), BackendError>;

    /// Sets the most frames per second the page paints, already checked to be in
    /// `1..=MAX_FRAME_RATE`.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn set_frame_rate(&mut self, page: PageId, frames_per_second: u32) -> Result<(), BackendError>;

    /// Holds the main frame's navigations and redirects to `origin` (a normalized serialized
    /// origin), or lifts the hold.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn set_navigation_origin(
        &mut self,
        page: PageId,
        origin: Option<&str>,
    ) -> Result<(), BackendError>;

    /// Creates `devtools`, the DevTools companion page of `parent`: an offscreen frontend linked
    /// to `parent` in process, with a frame of `width`×`height` device pixels. Never a native
    /// window, never a debugging port. [`Self::close_page`] closes it and ends the link, so
    /// nothing still in flight reaches a later companion.
    ///
    /// # Errors
    ///
    /// The engine's refusal; the registry then forgets the companion.
    fn open_devtools(
        &mut self,
        parent: PageId,
        devtools: PageId,
        width: u32,
        height: u32,
        scale_milli: u32,
    ) -> Result<(), BackendError>;

    /// Reveals the node under the view point (`x`, `y`) of `parent` in its open companion's
    /// Elements panel, once the frontend is ready. A newer call replaces a pending one; closing
    /// the companion drops it.
    fn inspect(&mut self, parent: PageId, x: f32, y: f32);

    /// Whether `page`'s DevTools frontend set emulation overrides (`Emulation.*`) since the last
    /// [`Self::reset_emulation`], even if the companion has closed since.
    fn devtools_emulation(&self, page: PageId) -> bool;

    /// Answers a menu the backend opened, exactly once: `Some(command)` runs it, `None` cancels.
    /// The registry never passes Inspect here. A backend ignores an answer to a menu it no
    /// longer holds.
    fn answer_context_menu(&mut self, page: PageId, menu: MenuId, command: Option<i32>);

    /// Runs `source` in `document`. The registry has confirmed that `document` is the page's
    /// committed document at `origin`; the backend must still refuse to run it anywhere but in
    /// that document (a navigation may commit before the script reaches the renderer), and never
    /// in the main world when `world` is isolated. `None` defers the answer to
    /// [`BackendEvent::JsCompleted`] with `ticket`, which the backend must send, within
    /// `timeout_ms`, unless the page closes first.
    #[expect(clippy::too_many_arguments, reason = "one request's fields")]
    fn execute_js(
        &mut self,
        ticket: Ticket,
        page: PageId,
        document: DocumentId,
        origin: &str,
        world: &ScriptWorld,
        source: &str,
        timeout_ms: u32,
    ) -> Option<JsOutcome>;

    /// Sends one CDP command to the page's DevTools target. `None` defers the answer to
    /// [`BackendEvent::CdpCompleted`] with `ticket`.
    fn cdp(
        &mut self,
        ticket: Ticket,
        page: PageId,
        method: &str,
        params: &serde_json::Value,
    ) -> Option<CdpOutcome>;

    /// Clears every emulation override (`Emulation.*`) of the page's view, because its controller
    /// epoch ended: the controller's and its DevTools frontend's alike.
    fn reset_emulation(&mut self, page: PageId);

    /// Hands the backend the blob of `document`, or `None` when it is wiped. Never log it.
    fn set_document_blob(&mut self, page: PageId, document: DocumentId, blob: Option<&OpaqueBlob>);

    /// Arms the page's next main-frame document: it becomes `document` and runs `scripts` (whose
    /// origins match its own) before any of its own scripts. Replaces the previous arm. A
    /// backend that cannot inject a script (an isolated-world script at document start, say)
    /// must leave it out of [`BackendEvent::DocumentCommitted::injected`] rather than run it
    /// anywhere else.
    ///
    /// # Errors
    ///
    /// The engine's refusal; the registry then mints the next document's id itself and issues
    /// it no tokens.
    fn arm_document(
        &mut self,
        page: PageId,
        document: DocumentId,
        scripts: &[ArmedScript],
    ) -> Result<(), BackendError>;

    /// Names the commit `commit` of [`BackendEvent::DocumentCommitted`] as `document`.
    fn bind_document(&mut self, page: PageId, commit: u64, document: DocumentId);

    /// Answers a dialog the backend opened. The registry calls it exactly once per dialog it
    /// was told of (with the controller's answer, or `false` when the dialog is cancelled
    /// because no controller can answer it), except for one the backend dismissed itself; a
    /// backend must ignore an answer to a dialog it no longer holds.
    fn answer_dialog(&mut self, page: PageId, dialog: DialogId, accept: bool, text: Option<&str>);

    /// Answers a picker the backend opened, exactly once as [`Self::answer_dialog`]; empty
    /// `paths` cancels it. A cancelled download writes nothing.
    fn answer_picker(&mut self, page: PageId, picker: PickerId, paths: &[String]);

    /// Whether the page has painted since the last [`PageBackend::paint`].
    fn has_new_frame(&mut self, page: PageId) -> bool;

    /// Paints the page's newest frame into `bgra` (`width * 4` bytes per row).
    fn paint(&mut self, page: PageId, frame_no: u64, width: u32, height: u32, bgra: &mut [u8]);

    /// Drains what the pages did since the last call.
    fn poll_events(&mut self) -> Vec<BackendEvent>;

    /// Seals `page` for the credential lock that `ticket` asked for on `document`: drops every
    /// `ExecuteJs` and CDP step still queued or in flight for the page (the registry has already
    /// answered them), stops reporting its CDP events but for the two load events, and ends its
    /// debugging and capture state (paused debugger, breakpoints, inspect mode, `Runtime`,
    /// `Network`, `Fetch`, screencast, child sessions). It never blocks: the outcome arrives as
    /// [`BackendEvent::CredentialLockReady`], `sealed: false` on any failure or timeout.
    fn begin_credential_lock(&mut self, page: PageId, document: DocumentId, ticket: Ticket);

    /// Lifts the CDP event gate of [`Self::begin_credential_lock`]: the lock was released before
    /// exposure or a new document committed. Events from before this call are never reported.
    fn end_credential_lock(&mut self, page: PageId);

    /// Writes one credential in the renderer of `spec.document`, all in one renderer task. The
    /// backend must refuse to write anywhere but in that document at `spec.origin` (by URL and by
    /// security origin). `None` defers the answer to [`BackendEvent::FillCompleted`] with
    /// `ticket`, which the backend must send within `timeout` ([`FillReport::TimedOut`]) unless
    /// the page closes first.
    fn fill_credential(
        &mut self,
        ticket: Ticket,
        spec: FillSpec<'_>,
        timeout: std::time::Duration,
    ) -> Option<FillReport>;

    /// Starts an input barrier for `page` (see the module docs): `Some` when it is already
    /// settled, otherwise answered by [`BackendEvent::SealBarrierDone`] within `timeout`.
    fn seal_barrier(
        &mut self,
        ticket: Ticket,
        page: PageId,
        timeout: std::time::Duration,
    ) -> Option<Result<(), BackendError>>;
}
