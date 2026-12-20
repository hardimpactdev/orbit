//! The engine behind the Page Registry.
//!
//! [`PageBackend`] is everything the registry needs from a browser engine. The registry owns
//! identity, control and security state (page ids, document ids, controller epochs, input order,
//! per-document blobs and tokens, pending dialogs and pickers); the backend only renders pages and
//! reports what they do. Every call reaches the backend after the registry has checked the
//! sender's connection, role and epoch, so a backend never sees a refused command.
//!
//! This PR ships [`crate::stub::StubBackend`], a deterministic backend for the offline
//! multi-process proof. The Chromium backend lands with the pinned-CEF proof.

use conn_web_proto::{
    CdpOutcome, CloseReason, ConsoleLevel, DialogId, DialogKind, DocumentId, InputEvent, JsOutcome,
    LoadingState, OpaqueBlob, PageId, PagePolicy, PickerId, PickerMode, ProfileSelector,
    ScriptWorld,
};
use thiserror::Error;

/// A failed engine call. The registry answers the command with `Rejected { BackendFailed }`.
#[derive(Debug, Error)]
#[error("backend: {0}")]
pub struct BackendError(pub String);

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
    /// A new main-frame document committed. The registry gives it a fresh [`DocumentId`].
    DocumentCommitted {
        /// The page.
        page: PageId,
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
    /// The page opened a file or folder picker.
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
    /// The page's renderer died; the registry closes the page.
    Crashed {
        /// The page.
        page: PageId,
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

    /// Shows or hides the page.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn set_visible(&mut self, page: PageId, visible: bool) -> Result<(), BackendError>;

    /// Opens or closes DevTools.
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn set_devtools(
        &mut self,
        page: PageId,
        open: bool,
        inspect_at: Option<(f32, f32)>,
    ) -> Result<(), BackendError>;

    /// Runs `source` in `document`. The registry has already confirmed, in the same step, that
    /// `document` is the page's committed document at the expected origin.
    fn execute_js(
        &mut self,
        page: PageId,
        document: DocumentId,
        world: &ScriptWorld,
        source: &str,
        timeout_ms: u32,
    ) -> JsOutcome;

    /// Sends one CDP command to the page's DevTools target.
    fn cdp(&mut self, page: PageId, method: &str, params: &serde_json::Value) -> CdpOutcome;

    /// Clears every emulation override (`Emulation.*`) of the page's view, because its controller
    /// epoch ended.
    fn reset_emulation(&mut self, page: PageId);

    /// Hands the backend the blob of `document`, or `None` when it is wiped. Never log it.
    fn set_document_blob(&mut self, page: PageId, document: DocumentId, blob: Option<&OpaqueBlob>);

    /// Injects a document-start script into `document` (already token-substituted).
    ///
    /// # Errors
    ///
    /// The engine's refusal.
    fn inject_document_start(
        &mut self,
        page: PageId,
        document: DocumentId,
        source: &str,
        world: &ScriptWorld,
        all_frames: bool,
    ) -> Result<(), BackendError>;

    /// Answers a dialog the backend opened.
    fn answer_dialog(&mut self, page: PageId, dialog: DialogId, accept: bool, text: Option<&str>);

    /// Answers a picker the backend opened; empty `paths` cancels it.
    fn answer_picker(&mut self, page: PageId, picker: PickerId, paths: &[String]);

    /// Whether the page has painted since the last [`PageBackend::paint`].
    fn has_new_frame(&mut self, page: PageId) -> bool;

    /// Paints the page's newest frame into `bgra` (`width * 4` bytes per row).
    fn paint(&mut self, page: PageId, frame_no: u64, width: u32, height: u32, bgra: &mut [u8]);

    /// Drains what the pages did since the last call.
    fn poll_events(&mut self) -> Vec<BackendEvent>;
}
