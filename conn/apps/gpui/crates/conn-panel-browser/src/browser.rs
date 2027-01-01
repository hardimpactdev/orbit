//! Browser right-panel surface with Conn's ToolbarGroup navigation controls,
//! soft pill URL bar, and optional CEF-on-demand offscreen-rendered Chromium view.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::runtime_warmup;
use crate::screen_anchor;
use conn_desktop::vault::{PasskeyAnchor, PasskeyError, VaultClient};
use conn_desktop::vault::{
    VaultLoginField, VaultLoginFillLookup, VaultLoginItem, VaultLoginsResponse, VaultLoginsStatus,
    https_origin,
};
use conn_state::AnnotationRecord;
use conn_theme::Tokens;
use conn_ui::a11y::ConnA11yExt as _;
use conn_web::host_runtime::{DevToolsEvent, HostRuntime, HostView as BrowserView, ViewRequest};
use conn_web::{
    ContextMenuEvent, CursorKind, LoadReport, LoadSignal, Modifiers as WebModifiers,
    MouseButton as WebMouseButton, NewTabRequest, Rect as WebRect, WebError, WebRuntimeState,
};
use conn_web_proto::{CloseReason, DialogRequest, DocumentId, PickerRequest};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{
    Escape, Input, InputEditsEvent, InputEvent, InputState, MoveDown, MoveUp,
};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Animation, AnimationExt as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    IntoElement, ParentElement, Render, Styled, Subscription, Transformation, Window, div,
    percentage, px,
};
use gpui_kit::{
    CursorStyle, FocusHandle, KeyDownEvent, KeyUpEvent, Modifiers as GpuiModifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, RenderImage, ScrollDelta,
    ScrollEvent, Task, TouchPhase, canvas,
};

use super::address_completion::{AddressCompletion, MAX_COMPLETIONS, render_completions};
use super::annotator_surfaces::{self, SurfaceHitTester};
use super::browser_context_menu::{MenuActions, OpenMenu, render_context_menu};
use super::browser_inline_logins::{
    self as inline, InlineEvent, InlineLogins, KeyOutcome, PickerActions, RowAction,
};
use super::browser_passkeys::{self as passkeys, PasskeyGate, PasskeyMessage, PasskeyOp};
use super::declarative_browser::icon_asset;
use crate::handover_observer::HandoverPage;
use crate::page_use::{PageNote, PageUse, same_address};
use crate::preview_host::{BrowserHandle, PageFacts};
use conn_annotations::{AnnotationAction, AnnotationSubject, AnnotationUiState, MoveTargets};
use conn_panel_proto::{ColorScheme, IconName, opens_in_system_browser};
#[cfg(feature = "panel-web-toolbar")]
use conn_panel_web_toolbar::{WebToolbar, host_script};
use conn_ui::chrome::{self, BarButtonState, ConnTooltipExt as _, FloatingSurfaceExt as _};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;

use crate::toolbar_region::{PageFrames, ToolbarRegion};

mod favicons;
mod history;
mod recent_page;
#[cfg(all(test, feature = "panel-web-toolbar"))]
mod toolbar_document_tests;
mod visits;

use self::history::{BrowserHistory, same_page};
use self::visits::{Visit, VisitTracker, now_ms};

const UI_TEXT_PX: f32 = 13.0;
const UI_LINE_HEIGHT_PX: f32 = 20.0;
const DEFAULT_URL_ENV: &str = "CONN_GPUI_BROWSER_URL";
const DEFAULT_FALLBACK_URL: &str = "about:blank";
/// `PreviewChromeRow`'s address placeholder.
const ADDRESS_PLACEHOLDER: &str = "Search or enter URL";
const SCROLL_LINE_PX: f32 = 40.0;
const OVERLAY_RPC_PREFIX: &str = "__CONN_OVERLAY_RPC__:";
const BROWSER_OVERLAY_BRIDGE_JS: &str = include_str!("browser_overlay_bridge.js");

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum OverlayBridgeMessage {
    #[serde(rename = "laravelToolbar", alias = "webToolbar")]
    WebToolbar {
        kind: String,
        #[serde(default)]
        data: serde_json::Value,
        #[serde(default)]
        url: String,
        /// The document that reports, as the bridge was told when it went in.
        #[serde(default)]
        document: Option<DocumentId>,
    },
    #[serde(rename = "laravelToolbarDetails", alias = "webToolbarDetails")]
    WebToolbarDetails {
        id: String,
        #[serde(default)]
        raw: serde_json::Value,
    },
    PreviewResult {
        #[serde(rename = "requestId")]
        request_id: String,
        ok: bool,
        #[serde(default)]
        value: serde_json::Value,
        #[serde(default)]
        error: Option<String>,
    },
    /// The focused sign-in field's kind and rectangle, never a value.
    CredentialInline {
        #[serde(default)]
        event: serde_json::Value,
    },
    /// The passkey shim's request or cancel. It holds the page's token and the request options,
    /// never the page's address.
    Passkey {
        token: String,
        op: String,
        id: String,
        #[serde(default)]
        mode: String,
        #[serde(default)]
        options: String,
        /// The page asked with `mediation: "conditional"`. Anything but a boolean drops the message.
        #[serde(default)]
        conditional: bool,
    },
}

enum BrowserOverlayEvent {
    CredentialInline(InlineEvent),
    /// The page's own icon as PNG, with the address it was reported for.
    Favicon {
        page: String,
        png: Vec<u8>,
    },
    Passkey(PasskeyMessage),
    WebToolbar {
        kind: String,
        data: serde_json::Value,
        url: String,
        document: Option<DocumentId>,
    },
    WebToolbarDetails {
        id: String,
        raw: serde_json::Value,
    },
    ToolbarResponse(conn_web::ToolbarResponse),
    /// The document the page's scripts run in from now on, and its address.
    Committed(DocumentId, String),
    /// The main frame began a new document, at this address.
    LoadStart {
        url: String,
        report: LoadReport,
    },
    LoadFailed(LoadReport),
    PreviewResult {
        request_id: String,
        ok: bool,
        value: serde_json::Value,
        error: Option<String>,
    },
    /// The main frame finished a document: its address and CEF's status code.
    LoadEnd {
        url: String,
        status: i32,
        report: LoadReport,
    },
    ContextMenu(ContextMenuEvent),
    OpenTab(NewTabRequest),
    /// A JavaScript dialog the user answers (one the agent holds never comes here).
    Dialog(DialogRequest),
    /// An upload picker the user answers, or a download's save picker.
    Picker(PickerRequest),
    DevTools(DevToolsEvent),
    /// The page closed under the tab: it crashed, or the host died or shut down.
    Closed(CloseReason),
}

/// Why a browser is told to load an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Navigation {
    /// The user opened it: the address bar, a link in chat, a Recently used row, an Open URL route.
    /// It goes into the history.
    User,
    /// A tab came back with the address it had: restored at startup, or made again after its
    /// browser was closed. It never goes into the history.
    Restore,
}

/// What a browser tab tells its host.
#[derive(Clone, Debug)]
pub enum BrowserTabEvent {
    /// The tab's title (page title or host) changed.
    TitleChanged,
    /// The page's committed address changed: typed, a link, a redirect, back or forward.
    AddressChanged,
    /// What agents read of the page changed (address, title, loading, history, load failure).
    NavChanged,
    /// The page opened a link in a new tab (`target=_blank`, Cmd-click, middle click).
    OpenTab(NewTabRequest),
}

#[derive(Default)]
struct VaultLoginUiState {
    open: bool,
    loading: bool,
    status: Option<VaultLoginsStatus>,
    items: Vec<VaultLoginItem>,
    /// Vault's icons for `items`, decoded once.
    icons: inline::ItemIcons,
    error: Option<String>,
    feedback: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RuntimePhase {
    Idle,
    Downloading(u8),
    Starting,
    Running,
    Failed(String),
}

static NEXT_ANNOTATOR_SURFACE_ID: AtomicU64 = AtomicU64::new(1);

/// Lightweight fingerprint of the Vault controls
/// so [`super::declarative_browser::DeclarativeBrowserPanel`] only repaints its toolbar
/// when toolbar-visible state changes, never on 60fps CEF page frames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowserChromeSnapshot {
    /// Lets visibility tests count annotation syncs without repainting production toolbars.
    #[cfg(any(test, feature = "test-support"))]
    pub annotations_revision: u64,
    pub vault_open: bool,
    /// An explicit passkey ceremony waits for Vault. A conditional offer never shows here.
    pub passkey_active: bool,
    pub is_https: bool,
}

/// Browser right-panel surface with navigation toolbar, soft URL field, and
/// on-demand CEF offscreen-rendered view.
pub struct BrowserPanel {
    toolbar: Entity<ToolbarRegion<Self>>,
    frames: Entity<PageFrames>,
    card_clip: conn_ui::chrome::CardClip,
    tokens: Tokens,
    project_id: Option<String>,
    /// When true, `DeclarativeBrowserPanel` renders the toolbar chrome around this panel's body.
    hide_toolbar: bool,
    /// Persisted color-scheme emulation applied via CDP `Emulation.setEmulatedMedia`.
    color_scheme: conn_panel_proto::ColorScheme,
    #[cfg(any(test, feature = "test-support"))]
    annotations_revision: u64,
    url_input: Entity<InputState>,
    /// What the built-in toolbar's address field offers for the typed text.
    completion: AddressCompletion,
    url: String,
    /// The URL last written into the address field, so it follows navigation.
    shown_url: String,
    _subscriptions: Vec<Subscription>,
    phase: RuntimePhase,
    focus_handle: FocusHandle,
    view: Rc<RefCell<Option<BrowserView>>>,
    /// Stable surface id published to Annotator while this tab's CEF page is visible.
    annotator_id: String,
    annotator_state: annotator_surfaces::SurfaceState,
    /// The page has no thread a pin could belong to ([`Self::withhold_from_annotator`]).
    annotator_withheld: bool,
    /// Cached CDP hit-tester for the live `BrowserView`.
    hit_tester: Rc<RefCell<Option<Arc<dyn SurfaceHitTester>>>>,
    rendered_frame: Option<(u64, Arc<RenderImage>)>,
    wake_task: Option<Task<()>>,
    overlay_task: Option<Task<()>>,
    last_bounds: Rc<Cell<Option<WebRect>>>,
    last_scale: Rc<Cell<f32>>,
    creating_view: Rc<Cell<bool>>,
    /// Whether the shell shows this panel (right panel open, Browser tab active).
    /// When false, CEF is marked hidden so it stops painting.
    visible: Rc<Cell<bool>>,
    /// Size and scale last sent to CEF (`(width_px, height_px, scale_bits)`).
    applied_size: Rc<Cell<Option<(i32, i32, u32)>>>,
    /// Hidden state last sent to CEF.
    applied_hidden: Rc<Cell<Option<bool>>>,
    /// Paint rate last sent to CEF, from the display's refresh rate.
    applied_frame_rate: Rc<Cell<Option<i32>>>,
    /// Sub-pixel trackpad scroll carried between wheel events.
    wheel: conn_web::WheelAccumulator,
    /// Pending `preview_*` JS evaluations / snapshots / actions awaiting console reply.
    pending_preview:
        HashMap<String, tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>>,
    #[cfg(feature = "automation")]
    preview_seq: u64,
    /// Shared project annotations queue & click-to-annotate state.
    annotations: AnnotationUiState,
    /// Vault login autofill popover state for HTTPS pages.
    vault_logins: VaultLoginUiState,
    /// The picker under a focused sign-in field of an HTTPS page.
    inline_logins: InlineLogins,
    /// The tab's passkey ceremony or conditional offer, if Vault holds one.
    passkeys: PasskeyGate,
    /// The token of the page the main frame shows, set by the browser as each document starts.
    passkey_token: passkeys::SharedToken,
    /// The window this panel last drew in. A passkey request asks it where the page area is on
    /// screen, so Vault can open its panel there.
    window_handle: Option<gpui_kit::AnyWindowHandle>,
    /// JavaScript dialogs the page opened, waiting for the next draw (which has the window to
    /// show them in).
    page_dialogs: std::collections::VecDeque<DialogRequest>,
    /// A `prompt()` the user is answering in the panel.
    prompt_dialog: Option<PromptDialog>,
    /// The tab's DevTools window, while it is open.
    devtools_window: Option<gpui_kit::WindowHandle<crate::devtools_window::DevToolsWindow>>,
    /// Replies sent to the page's passkey shim, view or not, so tests can read them.
    #[cfg(any(test, feature = "test-support"))]
    passkey_replies: RefCell<Vec<String>>,
    /// The Vault stand-in this panel's ceremonies reach in tests, so they can count its calls.
    #[cfg(any(test, feature = "test-support"))]
    passkey_vault: conn_desktop::vault::fake::FakeVault,
    /// The Laravel debug bar under the page (`x-toolbar` headers and `__LARAVEL_TOOLBAR_DATA__`).
    #[cfg(feature = "panel-web-toolbar")]
    laravel_toolbar: Entity<WebToolbar>,
    /// A task follows the runtime warm-up and updates `phase`.
    polling_runtime: bool,
    /// The page's right-click menu while it is open. Dropping it cancels it.
    context_menu: Option<OpenMenu>,
    /// The user has asked for a page (typed an address, used back, forward or reload, or clicked
    /// in the page), so a load is theirs and the reload button may spin.
    user_load: bool,
    /// The page's title in a test, which has no view.
    #[cfg(any(test, feature = "test-support"))]
    title_for_test: Option<String>,
    /// Whether the page's address is one the user or an agent chose here ([`Self::note`]).
    page_use: PageUse,
    /// How many addresses the user or an agent asked this tab for ([`PageNote::asked`]).
    asked: u32,
    /// Where another Mac moved this tab while the page stayed for its typed text.
    moved_to: Option<String>,
    /// The address the page showed when [`Self::url`] was asked for, until a document starts.
    leaving: Option<String>,
    /// The project history this panel feeds: the addresses it opens, and their titles.
    visits: VisitTracker,
    /// Redraws the new-tab page when any panel changes the app's history. Dropping it stops it.
    _history_changes: Task<()>,
    /// The history revision the new-tab page last drew, so a change this panel already shows does
    /// not draw it twice.
    shown_history_revision: Cell<u64>,
    /// What agents read of this page (`preview_status`): thread-safe, and the same handle across
    /// the browsers the panel closes and makes again for this tab.
    host_handle: Arc<BrowserHandle>,
    /// The tab title last reported with [`BrowserTabEvent::TitleChanged`].
    reported_title: String,
    /// The address last reported with [`BrowserTabEvent::AddressChanged`].
    reported_url: String,
    /// Which document the page is on, for the scripts Conn runs in it.
    page_document: PageDocument,
    /// A page loaded while hidden; its bridge goes in when it shows.
    load_injection_pending: bool,
    /// A page started loading while hidden; the debug bar's host script goes in when it shows.
    host_script_pending: bool,
    #[cfg(any(test, feature = "test-support"))]
    host_scripts: Cell<usize>,
    /// The automation hook needs this page while it is hidden, so its view is made anyway.
    view_while_hidden: Rc<Cell<bool>>,
    /// The page the next view takes over instead of making one ([`Self::take_over`]).
    reattach: Rc<Cell<Option<LeftPage>>>,
    /// The page this panel stands in for in a test, which has no view.
    #[cfg(any(test, feature = "test-support"))]
    page_for_test: Option<conn_web_proto::PageId>,
    /// The addresses this panel loaded.
    #[cfg(any(test, feature = "test-support"))]
    loads_for_test: usize,
    /// Preview requests the automation hook sent this page, view or not.
    #[cfg(all(any(test, feature = "test-support"), feature = "automation"))]
    preview_requests: Cell<usize>,
    #[cfg(any(test, feature = "test-support"))]
    bridge_injections: Cell<usize>,
    /// Fields the Vault fill path put into the page, in order.
    #[cfg(any(test, feature = "test-support"))]
    filled: RefCell<Vec<VaultLoginField>>,
    #[cfg(any(test, feature = "test-support"))]
    sent_pointer: Vec<(&'static str, i32, i32)>,
    #[cfg(any(test, feature = "test-support"))]
    sent_keys: Vec<String>,
    /// The load error view's Retry, a tab stop.
    load_error_retry_focus: FocusHandle,
    /// A main-frame load error standing in for Chromium's, for headless tests of the error view.
    #[cfg(any(test, feature = "test-support"))]
    load_error_for_test: Option<conn_web::LoadError>,
    /// The addresses the error view's Retry loaded.
    #[cfg(any(test, feature = "test-support"))]
    retries_for_test: Vec<String>,
}

impl EventEmitter<AnnotationAction> for BrowserPanel {}
impl EventEmitter<BrowserTabEvent> for BrowserPanel {}

impl Drop for BrowserPanel {
    fn drop(&mut self) {
        self.hit_tester.borrow_mut().take();
        annotator_surfaces::remove(&self.annotator_id);
    }
}

impl fmt::Debug for BrowserPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserPanel")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl BrowserPanel {
    pub fn new(
        tokens: Tokens,
        card_clip: conn_ui::chrome::CardClip,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let initial_url = default_browser_url();
        let url_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(ADDRESS_PLACEHOLDER);
            input.set_value(address_text(&initial_url), window, cx);
            input
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &url_input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let find = this.completer();
                    if this.completion.edited(find, input, window, cx).is_some() {
                        cx.notify();
                    }
                }
                InputEvent::Blur => {
                    if this.completion.dismiss(input, window, cx) {
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } => {
                    if let Some(url) = this.completion.accept(None, input, window, cx) {
                        this.navigate(url, cx);
                        return;
                    }
                    let raw = input.read(cx).value().to_string();
                    let normalized = normalize_url(&raw);
                    if address_text(&normalized) != raw {
                        let value = address_text(&normalized);
                        input.update(cx, |state, cx| state.set_value(value, window, cx));
                    }
                    this.navigate(normalized, cx);
                }
                InputEvent::Focus => {}
            },
        ));
        subscriptions.push(
            cx.subscribe(&url_input, |this, _, event: &InputEditsEvent, _| {
                this.completion.note_edits(event);
            }),
        );

        subscriptions.push(cx.observe(&url_input, |this, input, cx| {
            this.completion.note_selection(&input, cx);
        }));

        let focus_handle = cx.focus_handle();
        subscriptions.push(cx.on_focus(&focus_handle, window, |this, _window, _cx| {
            if let Some(view) = this.view.borrow().as_ref() {
                view.set_focus(true);
            }
        }));
        subscriptions.push(cx.on_blur(&focus_handle, window, |this, _window, _cx| {
            if let Some(view) = this.view.borrow().as_ref() {
                view.set_focus(false);
            }
        }));

        // A closed tab releases this panel: free its last frame from the sprite atlas (only a
        // newer frame frees the one before) and close its Chromium browser.
        cx.on_release(|this: &mut Self, cx| this.release(cx))
            .detach();

        let annotations = AnnotationUiState::new(AnnotationSubject::Page, window, cx, |_, _, _| {});
        let view = Rc::new(RefCell::new(None));
        let last_bounds = Rc::new(Cell::new(None));
        #[cfg(feature = "panel-web-toolbar")]
        let laravel_toolbar = cx.new(|cx| {
            let clip = card_clip.clone();
            WebToolbar::new(tokens.clone(), view.clone(), last_bounds.clone(), cx)
                .with_frame_corners(move |bounds| clip.frame_corners(bounds))
                .docked()
        });

        // The history is shared by every panel and window: a page another panel records, titles
        // or removes shows here as soon as it changes, with no polling. A panel that does not show
        // the new-tab page has nothing to redraw.
        let mut history_changes = BrowserHistory::global().subscribe();
        let history_task = cx.spawn(async move |this, cx| {
            while history_changes.changed().await.is_ok() {
                let alive = this.update(cx, |panel, cx| {
                    if panel.visible.get()
                        && panel.recent_page_visible()
                        && panel.shown_history_revision.get() != BrowserHistory::global().revision()
                    {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let panel = cx.entity();
        Self {
            toolbar: cx.new(|cx| ToolbarRegion::new(&panel, Self::render_toolbar, cx)),
            frames: cx.new(|_| PageFrames::default()),
            card_clip,
            tokens,
            project_id: None,
            hide_toolbar: false,
            color_scheme: conn_panel_proto::ColorScheme::System,
            #[cfg(any(test, feature = "test-support"))]
            annotations_revision: 0,
            url_input,
            completion: AddressCompletion::default(),
            shown_url: initial_url.clone(),
            url: initial_url,
            _subscriptions: subscriptions,
            phase: initial_phase(),
            focus_handle,
            view,
            annotator_state: annotator_surfaces::SurfaceState::browser(),
            annotator_withheld: false,
            annotator_id: format!(
                "browser.tab.{}",
                NEXT_ANNOTATOR_SURFACE_ID.fetch_add(1, Ordering::Relaxed)
            ),
            hit_tester: Rc::new(RefCell::new(None)),
            rendered_frame: None,
            wake_task: None,
            overlay_task: None,
            last_bounds,
            last_scale: Rc::new(Cell::new(window.scale_factor().max(1.0))),
            creating_view: Rc::new(Cell::new(false)),
            visible: Rc::new(Cell::new(false)),
            applied_size: Rc::new(Cell::new(None)),
            applied_hidden: Rc::new(Cell::new(None)),
            applied_frame_rate: Rc::new(Cell::new(None)),
            wheel: conn_web::WheelAccumulator::default(),
            pending_preview: HashMap::new(),
            #[cfg(feature = "automation")]
            preview_seq: 0,
            annotations,
            vault_logins: VaultLoginUiState::default(),
            inline_logins: InlineLogins::default(),
            passkeys: PasskeyGate::default(),
            passkey_token: passkeys::SharedToken::default(),
            window_handle: None,
            page_dialogs: std::collections::VecDeque::new(),
            prompt_dialog: None,
            devtools_window: None,
            #[cfg(any(test, feature = "test-support"))]
            passkey_replies: RefCell::new(Vec::new()),
            #[cfg(any(test, feature = "test-support"))]
            passkey_vault: passkeys::stub_vault(),
            #[cfg(feature = "panel-web-toolbar")]
            laravel_toolbar,
            polling_runtime: false,
            context_menu: None,
            user_load: false,
            #[cfg(any(test, feature = "test-support"))]
            title_for_test: None,
            page_use: PageUse::default(),
            asked: 0,
            moved_to: None,
            leaving: None,
            visits: VisitTracker::default(),
            _history_changes: history_task,
            shown_history_revision: Cell::new(0),
            host_handle: Arc::new(BrowserHandle::default()),
            reported_title: String::new(),
            reported_url: String::new(),
            page_document: PageDocument::default(),
            load_injection_pending: false,
            host_script_pending: false,
            #[cfg(any(test, feature = "test-support"))]
            host_scripts: Cell::new(0),
            view_while_hidden: Rc::new(Cell::new(false)),
            reattach: Rc::new(Cell::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            page_for_test: None,
            #[cfg(any(test, feature = "test-support"))]
            loads_for_test: 0,
            #[cfg(all(any(test, feature = "test-support"), feature = "automation"))]
            preview_requests: Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            bridge_injections: Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            filled: RefCell::new(Vec::new()),
            #[cfg(any(test, feature = "test-support"))]
            sent_pointer: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            sent_keys: Vec::new(),
            load_error_retry_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            #[cfg(any(test, feature = "test-support"))]
            load_error_for_test: None,
            #[cfg(any(test, feature = "test-support"))]
            retries_for_test: Vec::new(),
        }
        .with_reported_title()
    }

    fn release(&mut self, cx: &mut gpui_kit::App) {
        self.hit_tester.borrow_mut().take();
        annotator_surfaces::remove(&self.annotator_id);
        if let Some((_, image)) = self.rendered_frame.take() {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
        self.wake_task = None;
        self.overlay_task = None;
        self.host_handle.set_control(None);
        // Closing the tab ends a ceremony Vault is still showing.
        self.passkeys.cancel();
        let view = self.view.borrow_mut().take();
        if let Some(view) = view {
            view.close();
        }
    }

    fn with_reported_title(mut self) -> Self {
        self.reported_title = self.tab_title();
        self
    }

    /// Names the project whose history this panel reads and feeds, and the host its environment
    /// runs on (so a page on that host is the page on `localhost`). An absent or empty key means
    /// the context is still loading: addresses opened meanwhile wait and are recorded once it is
    /// known. The history is the app's own, so this is also where the new-tab rows come from.
    pub fn set_history_context(
        &mut self,
        project_key: Option<String>,
        environment_hostname: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        for visit in self.visits.set_context(project_key, environment_hostname) {
            self.record_visit(&visit);
        }
        self.sync_history_title();
        cx.notify();
    }

    fn record_visit(&self, visit: &Visit) {
        if let Some(key) = self.visits.project_key() {
            BrowserHistory::global().record_visit(
                key,
                &visit.url,
                visit.at_ms,
                self.visits.environment_hostname(),
            );
            if let Some(page) = &visit.page {
                BrowserHistory::global().confirm_visit(
                    key,
                    &visit.url,
                    page,
                    visit.at_ms,
                    self.visits.environment_hostname(),
                );
            }
        }
    }

    /// Finds the addresses of this project that loaded before and start with the typed text,
    /// newest first.
    pub(crate) fn completer(&self) -> impl FnOnce(&str) -> Vec<String> + use<> {
        let key = self.visits.project_key().map(str::to_owned);
        move |typed| {
            key.map_or_else(Vec::new, |key| {
                BrowserHistory::global().completions(&key, typed, MAX_COMPLETIONS)
            })
        }
    }

    /// Takes a load report of the page. The page of the opened address may complete once it loaded,
    /// in the project it was opened in: this tab can be another project's by then.
    fn load_reported(&mut self, report: LoadReport) {
        if let Some(visit) = self.visits.load_reported(report) {
            BrowserHistory::global().confirm_visit(
                &visit.project_key,
                &visit.opened,
                &visit.page,
                visit.at_ms,
                visit.environment_hostname.as_deref(),
            );
        }
    }

    /// Whether the page area (the page, or what stands in for it) or the built-in toolbar's
    /// address field has the keyboard.
    #[must_use]
    pub fn has_keyboard(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.focus_handle.contains_focused(window, cx)
            || self.url_input.focus_handle(cx).is_focused(window)
    }

    /// Gives the built-in toolbar's address field the keyboard, its address selected.
    pub fn focus_address(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.url_input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    }

    fn step_completion(&mut self, down: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.completion.step(down, &self.url_input, window, cx) {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn dismiss_completion(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.completion.dismiss(&self.url_input, window, cx) {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn choose_completion(&mut self, index: usize, window: &mut Window, cx: &mut Context<'_, Self>) {
        let url = self
            .completion
            .accept(Some(index), &self.url_input, window, cx);
        if let Some(url) = url {
            self.navigate(url, cx);
        }
    }

    /// Gives the history the title of the opened page, once Chromium has settled on that address.
    /// It never adds a page, so a page removed from the history stays out.
    fn sync_history_title(&mut self) {
        if !self.visits.is_watching() {
            return;
        }
        let (url, title) = {
            let guard = self.view.borrow();
            let Some(view) = guard.as_ref() else {
                return;
            };
            (view.url(), view.title())
        };
        if let Some((opened, title)) = self.visits.title_for(&url, &title)
            && let Some((key, hostname)) = self.visits.opened_in()
        {
            BrowserHistory::global().set_title(key, &opened, &title, hostname);
        }
    }

    /// The main frame settled on `url`. This never records a visit: it only lets the title of the
    /// address the user opened follow, when this is that page and it loaded.
    fn page_settled(&mut self, url: &str, status: i32) {
        let failed = self
            .view
            .borrow()
            .as_ref()
            .is_some_and(|view| view.load_error().is_some());
        let host = self.visits.environment_hostname().map(str::to_owned);
        self.visits
            .load_finished(url, status, failed, |opened, page| {
                same_page(opened, page, host.as_deref())
            });
        self.sync_history_title();
    }

    /// The project key this panel keeps its history under, once the app named it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn history_context_for_test(&self) -> Option<String> {
        self.visits.project_key().map(str::to_owned)
    }

    /// Stands in for Chromium loading `url` with `status`: its document starts and finishes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_for_test(&mut self, url: &str, status: i32) {
        self.load_moved_for_test(url, url, status);
    }

    /// [`Self::load_for_test`] of a document committed at `committed` whose script changes its
    /// address to `url` before it finishes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_moved_for_test(&mut self, committed: &str, url: &str, status: i32) {
        let stamp = self.visits.load_stamp();
        let started = stamp.report(LoadSignal::Started);
        self.visits.document_started(committed, started);
        self.load_reported(stamp.report(LoadSignal::Finished {
            url: url.to_owned(),
            status,
        }));
    }

    /// What the address field offers for `typed` in the project of `key`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn completions_for_test(key: &str, typed: &str) -> Vec<String> {
        BrowserHistory::global().completions(key, typed, MAX_COMPLETIONS)
    }

    /// Restarts the app's history: what its file does not keep is gone.
    #[cfg(any(test, feature = "test-support"))]
    pub fn restart_history_for_test() {
        BrowserHistory::global().restart_for_test();
    }

    /// The app's history as its file holds it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn history_file_for_test() -> String {
        BrowserHistory::global().file_for_test()
    }

    /// How many addresses this tab was asked to open.
    #[cfg(any(test, feature = "test-support"))]
    pub fn asked_for_test(&self) -> u32 {
        self.asked
    }

    /// The built-in toolbar's address field.
    #[cfg(any(test, feature = "test-support"))]
    pub fn address_input_for_test(&self) -> Entity<InputState> {
        self.url_input.clone()
    }

    /// `(address, title)` of the pages the app's history holds under `key`, newest first.
    #[cfg(any(test, feature = "test-support"))]
    pub fn history_for_test(key: &str) -> Vec<(String, Option<String>)> {
        BrowserHistory::global()
            .recent(key, history::MAX_ENTRIES_PER_PROJECT)
            .into_iter()
            .map(|entry| (entry.url, entry.title))
            .collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn target_url(&self) -> &str {
        &self.url
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn visible_for_test(&self) -> bool {
        self.visible.get()
    }

    /// Feeds the page's watcher message (the JSON `credentialInline` carries) as the console
    /// bridge would after parsing. Malformed ones are dropped, as there.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inline_event_for_test(&mut self, event: &serde_json::Value, cx: &mut Context<'_, Self>) {
        if let Some(event) = inline::parse_inline_event(event) {
            self.on_inline_event(event, cx);
        }
    }

    /// A plain key press; `true` when the picker took it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inline_key_for_test(&mut self, key: &str, cx: &mut Context<'_, Self>) -> bool {
        self.handle_inline_key(key, cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn inline_shown_for_test(&self) -> bool {
        self.inline_logins.shown()
    }

    /// The picker's rows as their accessible labels.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inline_labels_for_test(&self) -> Vec<String> {
        self.inline_logins.labels()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn filled_for_test(&self) -> Vec<VaultLoginField> {
        self.filled.borrow().clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn annotations_for_test(&self) -> &AnnotationUiState {
        &self.annotations
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn focus_for_test(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        window.focus(&self.focus_handle, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn project_for_test(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    /// The tab strip's title (`surfaceTitle`): the page title, else its host, else Browser.
    pub fn tab_title(&self) -> String {
        let view = self.view.borrow();
        match view.as_ref() {
            Some(view) => conn_state::browser_tab_title(&view.title(), &view.url()),
            #[cfg(any(test, feature = "test-support"))]
            None if self.title_for_test.is_some() => conn_state::browser_tab_title(
                self.title_for_test.as_deref().unwrap_or(""),
                &self.url,
            ),
            None => conn_state::browser_tab_title("", &self.url),
        }
    }

    /// Whether the page's title, address, loading or history state changed since `seen`, which
    /// it then records. A wake with no change is a new frame.
    fn page_state_changed(&self, seen: &mut Option<u64>) -> bool {
        let current = self
            .view
            .borrow()
            .as_ref()
            .map(BrowserView::page_state_generation);
        page_state_advanced(current, seen)
    }

    #[cfg(test)]
    pub(crate) fn frames_drawn_for_test(&self, cx: &gpui_kit::App) -> usize {
        self.frames.read(cx).renders
    }

    /// The page woke this panel. A new frame only repaints the page: the title, address and
    /// history are read again, and the toolbar drawn again, when the page says one changed.
    pub(crate) fn page_woke(&mut self, seen: &mut Option<u64>, cx: &mut Context<'_, Self>) {
        if self.page_state_changed(seen) {
            self.report_title(cx);
            cx.notify();
        } else {
            self.frames.update(cx, |_, cx| cx.notify());
        }
    }

    /// Tells the host when the tab title or the committed address changed.
    fn report_title(&mut self, cx: &mut Context<'_, Self>) {
        let title = self.tab_title();
        if title != self.reported_title {
            self.reported_title = title;
            cx.emit(BrowserTabEvent::TitleChanged);
        }
        let url = self.current_url();
        if url != self.reported_url {
            self.reported_url = url;
            cx.emit(BrowserTabEvent::AddressChanged);
        }
        if self.host_handle.set_facts(self.page_facts()) {
            cx.emit(BrowserTabEvent::NavChanged);
        }
        // A title can arrive after the page settles.
        self.sync_history_title();
    }

    /// What agents read of the page now.
    fn page_facts(&self) -> PageFacts {
        let view = self.view.borrow();
        let Some(view) = view.as_ref() else {
            let blank = is_blank_page(&self.url);
            return PageFacts {
                url: if blank {
                    String::new()
                } else {
                    self.url.clone()
                },
                loading: self.user_load && !blank,
                ..PageFacts::default()
            };
        };
        let url = Some(view.url())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.url.clone());
        let blank = is_blank_page(&url);
        PageFacts {
            loading: view.is_loading() && !blank,
            title: view.title(),
            url: if blank { String::new() } else { url },
            can_go_back: view.can_go_back(),
            can_go_forward: view.can_go_forward(),
            load_error: view
                .load_error()
                .map(|error| (i64::from(error.code), error.text)),
        }
    }

    /// Shares the tab's handle with the preview host, so one handle serves the tab for as long
    /// as the tab lives.
    pub fn set_host_handle(&mut self, handle: Arc<BrowserHandle>) {
        if !Arc::ptr_eq(&self.host_handle, &handle) {
            self.host_handle.set_control(None);
        }
        handle.set_control(self.view.borrow().as_ref().and_then(BrowserView::control));
        handle.set_facts(self.page_facts());
        self.host_handle = handle;
    }

    /// Returns the shared [`BrowserHandle`] attached to this panel.
    #[cfg(any(test, feature = "test-support"))]
    pub fn host_handle(&self) -> Arc<BrowserHandle> {
        Arc::clone(&self.host_handle)
    }

    /// Detaches the current [`BrowserHandle`] (used when a declarative surface is unbound).
    pub fn clear_host_handle(&mut self) {
        self.host_handle.set_control(None);
        self.host_handle = Arc::new(BrowserHandle::default());
    }

    /// Hides the built-in toolbar row when `DeclarativeBrowserPanel` supplies the toolbar chrome.
    pub fn set_hide_toolbar(&mut self, hide: bool, cx: &mut Context<'_, Self>) {
        if self.hide_toolbar != hide {
            self.hide_toolbar = hide;
            cx.notify();
        }
    }

    /// Returns the persisted color-scheme override for this page.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn color_scheme(&self) -> conn_panel_proto::ColorScheme {
        self.color_scheme
    }

    /// Sets the page's emulated `prefers-color-scheme` via CDP and persists it across view creation.
    pub fn set_color_scheme(
        &mut self,
        scheme: conn_panel_proto::ColorScheme,
        cx: &mut Context<'_, Self>,
    ) {
        self.color_scheme = scheme;
        if let Some(view) = self.view.borrow().as_ref() {
            apply_color_scheme(view, scheme);
        }
        cx.notify();
    }

    /// Syncs navigation facts after an external `preview_host` agent operation.
    pub fn sync_from_agent(&mut self, navigated_url: Option<String>, cx: &mut Context<'_, Self>) {
        if let Some(url) = navigated_url
            && (self.view.borrow().is_none() || is_blank_page(&self.current_url()))
            && self.url != url
        {
            self.url = url;
            self.user_load = !is_blank_page(&self.url);
        }
        self.page_use.touch();
        self.report_title(cx);
        cx.notify();
    }

    /// Snapshot of toolbar-visible host chrome state for declarative host change detection.
    #[must_use]
    pub fn chrome_snapshot(&self) -> BrowserChromeSnapshot {
        BrowserChromeSnapshot {
            #[cfg(any(test, feature = "test-support"))]
            annotations_revision: self.annotations_revision,
            vault_open: self.vault_logins.open,
            passkey_active: self.passkeys.is_explicit_active(),
            is_https: https_origin(&self.current_url()).is_some(),
        }
    }

    /// Authoritative navigation snapshot formatted for `conn-browser-panel`.
    #[must_use]
    pub fn nav_state_for_declarative(&self, surface_id: &str) -> conn_panel_proto::PanelInbound {
        let url = self.current_url();
        let blank = is_blank_page(&url);
        let (title, loading, can_go_back, can_go_forward) = {
            let guard = self.view.borrow();
            match guard.as_ref() {
                Some(view) => (
                    view.title(),
                    view.is_loading() && !blank,
                    view.can_go_back(),
                    view.can_go_forward(),
                ),
                None => (String::new(), self.user_load && !blank, false, false),
            }
        };
        conn_panel_proto::PanelInbound::BrowserState {
            surface_id: surface_id.to_owned(),
            url,
            title,
            loading,
            can_go_back,
            can_go_forward,
            appearance: Some(self.color_scheme),
        }
    }

    /// A page the view committed while no frame ran, as the CEF view reports one in tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn commit_url_for_test(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        self.url = url.to_owned();
        self.report_title(cx);
    }

    /// The Laravel debug bar entity, for the host to follow its events.
    #[cfg(feature = "panel-web-toolbar")]
    pub fn laravel_toolbar(&self) -> Entity<WebToolbar> {
        self.laravel_toolbar.clone()
    }

    /// The Conn server the thread runs on: the debug bar changes only its Orbit Instance.
    pub fn set_environment(&mut self, environment_id: String, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-web-toolbar")]
        self.laravel_toolbar
            .update(cx, |bar, cx| bar.set_environment(environment_id, cx));
        #[cfg(not(feature = "panel-web-toolbar"))]
        let _ = (environment_id, cx);
    }

    /// The tab is in a window of its own: the Annotator is not offered its page, as there is no
    /// thread for a pin.
    pub fn withhold_from_annotator(&mut self) {
        self.annotator_withheld = true;
        annotator_surfaces::remove(&self.annotator_id);
    }

    /// Whether the Annotator is offered the page.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn offers_annotator_for_test(&self) -> bool {
        !self.annotator_withheld
    }

    /// Bind the visible tab to its owning environment, including linked threads.
    pub fn set_annotator_owner(
        &self,
        environment: Option<&str>,
        thread: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.annotator_state.set_browser_owner(environment, thread) {
            cx.notify();
        }
    }

    /// The workspace root: the debug bar opens source files only inside it.
    pub fn set_workspace_root(&mut self, root: Option<String>, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-web-toolbar")]
        self.laravel_toolbar.update(cx, |bar, cx| {
            bar.set_project_root(root.map(std::path::PathBuf::from), cx);
        });
        #[cfg(not(feature = "panel-web-toolbar"))]
        let _ = (root, cx);
    }

    pub fn set_project(&mut self, project_id: Option<String>, cx: &mut Context<'_, Self>) {
        if self.project_id != project_id {
            self.project_id = project_id;
            cx.notify();
        }
    }

    pub fn sync_annotations(
        &mut self,
        annotations: Vec<AnnotationRecord>,
        claimers: conn_state::ClaimerTitles,
        project_ready: bool,
        moves: MoveTargets,
        cx: &mut Context<'_, Self>,
    ) {
        if self.annotations.annotations == annotations
            && self.annotations.claimers == claimers
            && self.annotations.project_ready == project_ready
            && self.annotations.moves == moves
        {
            return;
        }
        self.annotations
            .sync(annotations, claimers, project_ready, moves);
        #[cfg(any(test, feature = "test-support"))]
        {
            self.annotations_revision = self.annotations_revision.wrapping_add(1);
        }
        cx.notify();
    }

    /// Where the page is drawn, once it has been.
    pub fn web_bounds(&self) -> Option<WebRect> {
        self.last_bounds.get()
    }

    /// Makes this page's view while it is hidden, at `bounds` if it was never drawn, so an agent
    /// can act on a tab that is not on screen.
    pub fn make_view_while_hidden(&mut self, bounds: Option<WebRect>, cx: &mut Context<'_, Self>) {
        self.view_while_hidden.set(true);
        if self.last_bounds.get().is_none() {
            self.last_bounds.set(bounds);
        }
        // Join startup or retry a failed warmup. Make the page once Chromium is ready.
        if self.view.borrow().is_none() && runtime_warmup::state() != WebRuntimeState::Running {
            runtime_warmup::begin(cx);
            if !runtime_warmup::disabled() {
                self.phase = runtime_phase(&runtime_warmup::state());
                self.poll_runtime_ready(cx);
                return;
            }
        }
        self.maybe_create_view_deferred(cx);
    }

    #[cfg(all(any(test, feature = "test-support"), feature = "automation"))]
    pub fn preview_requests(&self) -> usize {
        self.preview_requests.get()
    }

    /// The page's address now, else the one it was asked to load.
    pub fn page_url(&self) -> String {
        self.current_url()
    }

    /// The page this tab controls and a handle on its commands, for an update handover.
    #[must_use]
    pub fn handover_page(&self) -> Option<HandoverPage> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(page) = self.page_for_test {
            return Some(HandoverPage { page, client: None });
        }
        self.view.borrow().as_ref().map(HandoverPage::of)
    }

    /// Takes over `page`, which the Conn before this one left in the host process `incarnation`:
    /// nothing loads, and the page keeps what it holds. `url` is what the tab says until then, and
    /// what it loads when the page is gone. `focused` is whether the page has the keyboard, which
    /// it is not told again.
    pub fn take_over(
        &mut self,
        incarnation: conn_web::ipc::ProcessIncarnation,
        page: conn_web_proto::PageId,
        url: Option<String>,
        focused: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(url) = url {
            self.url = normalize_url(&url);
        }
        self.visits.restored();
        self.user_load = true;
        self.reattach.set(Some(LeftPage {
            incarnation,
            page,
            focused,
        }));
        #[cfg(any(test, feature = "test-support"))]
        if conn_ui::in_test() && !cx.has_global::<super::isolated_surface::TestViewOpener>() {
            self.page_for_test = Some(page);
            cx.notify();
            return;
        }
        // The host closes a page nobody holds for long, so this waits for no layout.
        self.make_view_while_hidden(Some(HIDDEN_PAGE_BOUNDS), cx);
    }

    /// The view of a page that was taken over is there: what a load would have told of it.
    fn page_taken_over(&mut self, cx: &mut Context<'_, Self>) {
        {
            let view = self.view.borrow();
            let Some(view) = view.as_ref() else {
                return;
            };
            if let Some((document, _)) = view.document() {
                self.page_document.committed(document, view.url());
            }
            self.page_document.loaded = !view.is_loading();
        }
        if self.page_document.loaded {
            self.inject_when_shown();
        }
        self.report_title(cx);
    }

    /// Whether the page itself has the keyboard, not the address field.
    #[must_use]
    pub fn page_has_keyboard(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    /// Gives the page the keyboard.
    pub fn focus_page(&self, window: &mut Window, cx: &mut gpui_kit::App) {
        window.focus(&self.focus_handle, cx);
    }

    /// Whether something of this tab is open over the page: a menu, a list or a question.
    #[must_use]
    pub fn overlay_open(&self) -> bool {
        self.context_menu.is_some()
            || self.vault_logins.open
            || self.inline_logins.shown()
            || self.completion.is_open()
            || self.prompt_dialog.is_some()
            || !self.page_dialogs.is_empty()
    }

    /// Makes this tab stand in for one whose view shows `page`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_page_for_test(&mut self, page: Option<conn_web_proto::PageId>) {
        self.page_for_test = page;
    }

    /// How many addresses this tab loaded. A page that was taken over loads none.
    #[cfg(any(test, feature = "test-support"))]
    pub fn loads_for_test(&self) -> usize {
        self.loads_for_test
    }

    /// The frame on screen now, so a placeholder can stand in for this page elsewhere.
    #[must_use]
    pub fn drawn_frame(&self) -> Option<Arc<RenderImage>> {
        self.rendered_frame
            .as_ref()
            .map(|(_, image)| Arc::clone(image))
    }

    /// Whether the page shows its load error instead of a frame.
    #[must_use]
    pub fn shows_load_error(&self) -> bool {
        self.page_load_error().is_some()
    }

    fn current_url(&self) -> String {
        self.view
            .borrow()
            .as_ref()
            .map(BrowserView::url)
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.url.clone())
    }

    /// A page finished loading. Its bridge goes in now only if it shows; a hidden tab
    /// takes it when it is shown, so a page in the background runs none of our scripts.
    fn on_load_end(&mut self, cx: &mut Context<'_, Self>) {
        self.page_document.loaded = true;
        // The shim goes in at document start; this is the backstop, and does nothing when it ran.
        self.ensure_passkey_shim();
        self.vault_logins.open = false;
        self.inject_when_shown();
        cx.notify();
    }

    /// The page's scripts run in `document` from now on. A page that loads fast, such as one the
    /// browser kept, has ended its load by now: the bridge that went in then met the document
    /// before this one, so it goes in again.
    fn on_document_commit(&mut self, document: DocumentId, url: String) {
        self.page_document.committed(document, url);
        if self.page_document.loaded {
            self.inject_when_shown();
        }
    }

    fn inject_when_shown(&mut self) {
        if self.visible.get() {
            self.inject_after_load();
        } else {
            self.load_injection_pending = true;
        }
    }

    /// A page started loading. The debug bar's host script goes in now only if it shows, as
    /// the bridge does on load end.
    fn on_load_start(&mut self, cx: &mut Context<'_, Self>) {
        // A new document has no focused field yet; its watcher reports one once the bridge is in.
        self.inline_logins.reset();
        let by_itself = self.page_use.document_started();
        self.forget_text();
        self.leaving = None;
        if let Some(url) = self.moved_to.take().filter(|_| by_itself) {
            // The form went without the user, on a timer or a sign-out.
            self.restore(url, cx);
        }
        self.visits.load_started();
        // The page that asked for a passkey is gone: end its ceremony and close the pipe to Vault.
        self.cancel_passkey(cx);
        if self.visible.get() {
            self.inject_host_script();
        } else {
            self.host_script_pending = true;
        }
        #[cfg(feature = "panel-web-toolbar")]
        self.laravel_toolbar
            .update(cx, |bar, cx| bar.on_load_start(cx));
    }

    /// Puts the passkey shim into the main frame of an HTTPS page that has a token. Safe to run
    /// again: a page that already has it ignores a second copy.
    fn ensure_passkey_shim(&self) {
        let token = self.page_passkey_token();
        let Some(script) = token.as_deref().and_then(passkeys::shim_script) else {
            return;
        };
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(&script);
        }
    }

    /// The token of the document the tab shows now: the one the host gave it, else (no host page,
    /// as in tests) the one made for it here.
    fn page_passkey_token(&self) -> Option<String> {
        if let Some(view) = self.view.borrow().as_ref() {
            return view.document_token(passkeys::TEMPLATE_ID);
        }
        self.passkey_token
            .lock()
            .ok()
            .and_then(|token| token.clone())
    }

    /// Answers the page's shim.
    fn reply_passkey(&self, id: &str, result: &Result<String, PasskeyError>) {
        #[cfg(any(test, feature = "test-support"))]
        self.passkey_replies.borrow_mut().push(match result {
            Ok(credential) => format!("{id}:ok:{credential}"),
            Err(error) => format!("{id}:{}", error.name()),
        });
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(&passkeys::reply_script(id, result));
        }
    }

    /// Ends the ceremony or the conditional offer without an answer: the page that asked is gone.
    fn cancel_passkey(&mut self, cx: &mut Context<'_, Self>) {
        if self.passkeys.has_any_active() {
            self.passkeys.cancel();
            cx.notify();
        }
    }

    /// Runs one message from the page's passkey shim. The address Vault sees is the browser's
    /// own, never the message's.
    fn on_passkey(&mut self, message: PasskeyMessage, cx: &mut Context<'_, Self>) {
        let page_token = self.page_passkey_token();
        match message.op {
            PasskeyOp::Abort { id } => {
                let waited = self.passkeys.is_explicit_active();
                self.passkeys
                    .abort(page_token.as_deref(), &message.token, &id);
                if waited {
                    cx.notify();
                }
            }
            PasskeyOp::Start {
                id,
                mode,
                options,
                conditional,
            } => {
                let page_url = self.current_url();
                let page = passkeys::ShownPage {
                    token: page_token.as_deref(),
                    url: &page_url,
                    visible: self.visible.get(),
                };
                let admitted =
                    self.passkeys
                        .admit(page, &message.token, &id, &mode, &options, conditional);
                let admitted = match admitted {
                    Ok(admitted) => admitted,
                    Err(error) => {
                        self.reply_passkey(&id, &Err(error));
                        return;
                    }
                };
                // Read when the page asks, not when it last drew: the window may have moved since.
                let anchor = self.page_anchor_on_screen(cx);
                let task = self.run_vault_passkey(admitted, anchor);
                self.passkeys.attach(&id, task.abort_handle());
                // A conditional offer changes nothing the panel draws.
                if !conditional {
                    cx.notify();
                }
                cx.spawn(async move |this, cx| {
                    let outcome = task.await;
                    let _ = this.update(cx, |panel, cx| panel.on_passkey_done(&id, outcome, cx));
                })
                .detach();
            }
        }
    }

    fn on_passkey_done(
        &mut self,
        id: &str,
        outcome: Result<Result<String, PasskeyError>, tokio::task::JoinError>,
        cx: &mut Context<'_, Self>,
    ) {
        let waited = self.passkeys.is_explicit_active();
        // A ceremony that was cancelled (a new page, an abort or a closed tab) gets no answer.
        if !self.passkeys.finish(id) {
            return;
        }
        let result = outcome.unwrap_or(Err(PasskeyError::NotAllowed));
        self.reply_passkey(id, &result);
        if waited {
            cx.notify();
        }
    }

    /// Where the page area is on screen right now, in AppKit screen coordinates. `None` when this
    /// panel has not drawn, the window is busy or has no native view, or nothing of the page shows:
    /// Vault then opens its panel where it always did. Placement only.
    fn page_anchor_on_screen(&self, cx: &mut Context<'_, Self>) -> Option<PasskeyAnchor> {
        let page = self.last_bounds.get()?;
        let handle = self.window_handle?;
        cx.update_window(handle, |_, window, _| {
            screen_anchor::page_anchor(window, (page.x, page.y, page.width, page.height))
        })
        .ok()
        .flatten()
    }

    /// Runs the ceremony in Vault off the UI thread. Aborting the task ends the exchange, which
    /// cancels the ceremony in Vault.
    fn run_vault_passkey(
        &self,
        request: passkeys::Admitted,
        anchor: Option<PasskeyAnchor>,
    ) -> tokio::task::JoinHandle<Result<String, PasskeyError>> {
        #[cfg(not(any(test, feature = "test-support")))]
        let client = VaultClient::new();
        #[cfg(any(test, feature = "test-support"))]
        let client = VaultClient::with_transport(self.passkey_vault.clone());
        conn_ui::RT.spawn(async move {
            client
                .passkey(
                    request.mode,
                    &request.url,
                    &request.options,
                    anchor,
                    request.conditional,
                )
                .await
        })
    }

    /// Takes one console message of the passkey shim, as the JSON it sends, the way the console
    /// bridge does.
    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_message_for_test(
        &mut self,
        message: &serde_json::Value,
        cx: &mut Context<'_, Self>,
    ) {
        if let Ok(OverlayBridgeMessage::Passkey {
            token,
            op,
            id,
            mode,
            options,
            conditional,
        }) = serde_json::from_str(&message.to_string())
            && let Some(message) =
                passkeys::parse_message(token, &op, id, mode, options, conditional)
        {
            self.on_passkey(message, cx);
        }
    }

    /// Makes the page's token as the browser does when a document starts.
    #[cfg(any(test, feature = "test-support"))]
    pub fn document_start_for_test(&self, url: &str) -> Option<String> {
        passkeys::document_script(url, &self.passkey_token)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_token_for_test(&self) -> Option<String> {
        self.page_passkey_token()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_replies_for_test(&self) -> Vec<String> {
        self.passkey_replies.borrow().clone()
    }

    /// Whether the toolbar says that Vault is being waited for.
    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_waiting_for_test(&self) -> bool {
        self.chrome_snapshot().passkey_active
    }

    /// Whether the tab holds a ceremony or a conditional offer.
    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_held_for_test(&self) -> bool {
        self.passkeys.has_any_active()
    }

    /// The panel's Vault stand-in, which outlives the panel.
    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_vault_for_test(&self) -> conn_desktop::vault::fake::FakeVault {
        self.passkey_vault.clone()
    }

    /// The panel's Vault stand-in's calls: how many started, and how many are still running.
    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_vault_calls_for_test(&self) -> (usize, usize) {
        (self.passkey_vault.started(), self.passkey_vault.in_flight())
    }

    fn inject_host_script(&mut self) {
        self.host_script_pending = false;
        #[cfg(any(test, feature = "test-support"))]
        self.host_scripts.set(self.host_scripts.get() + 1);
        #[cfg(feature = "panel-web-toolbar")]
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(&host_script());
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn load_start_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.on_load_start(cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn host_scripts_for_test(&self) -> usize {
        self.host_scripts.get()
    }

    fn inject_after_load(&mut self) {
        self.load_injection_pending = false;
        self.ensure_bridge_injected();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn load_end_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.on_load_end(cx);
    }

    /// Bridge injections so far, CEF view or not.
    #[cfg(any(test, feature = "test-support"))]
    pub fn bridge_injections_for_test(&self) -> usize {
        self.bridge_injections.get()
    }

    fn ensure_bridge_injected(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.bridge_injections.set(self.bridge_injections.get() + 1);
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_in_document(bridge_script);
        }
    }

    /// Evaluates JS in the active CEF page and returns its JSON result via the bridge.
    #[cfg(feature = "automation")]
    pub fn start_preview_eval(
        &mut self,
        expression: &str,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.preview_requests.set(self.preview_requests.get() + 1);
        self.ensure_bridge_injected();
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return Err("No active browser view.".to_owned());
        };
        self.preview_seq += 1;
        let req_id = format!("p{}", self.preview_seq);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_preview.insert(req_id.clone(), tx);
        let id_json = serde_json::to_string(&req_id).unwrap_or_else(|_| "\"\"".to_owned());
        let expr_json = serde_json::to_string(expression).unwrap_or_else(|_| "\"\"".to_owned());
        view.execute_javascript(&format!(
            "window.__CONN_GPUI_OVERLAY_BRIDGE__?.previewEval({id_json}, {expr_json});"
        ));
        Ok(rx)
    }

    /// Runs a structured `preview_*` helper (`snapshot` or `act`) in the active CEF page.
    #[cfg(feature = "automation")]
    pub fn start_preview_call(
        &mut self,
        op: &str,
        params: &serde_json::Value,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.preview_requests.set(self.preview_requests.get() + 1);
        self.ensure_bridge_injected();
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return Err("No active browser view.".to_owned());
        };
        self.preview_seq += 1;
        let req_id = format!("p{}", self.preview_seq);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_preview.insert(req_id.clone(), tx);
        let id_json = serde_json::to_string(&req_id).unwrap_or_else(|_| "\"\"".to_owned());
        let op_json = serde_json::to_string(op).unwrap_or_else(|_| "\"\"".to_owned());
        let params_json = serde_json::to_string(params).unwrap_or_else(|_| "{}".to_owned());
        view.execute_javascript(&format!(
            "window.__CONN_GPUI_OVERLAY_BRIDGE__?.previewCall({id_json}, {op_json}, {params_json});"
        ));
        Ok(rx)
    }

    /// Saves the active CEF view's latest BGRA frame as a PNG file.
    #[cfg(feature = "automation")]
    pub fn save_browser_screenshot(
        &self,
        path: &std::path::Path,
    ) -> Result<serde_json::Value, String> {
        use image::ImageEncoder as _;

        let frame = self
            .latest_frame()
            .ok_or_else(|| "No browser frame available yet.".to_owned())?;
        if frame.width == 0 || frame.height == 0 {
            return Err("Empty browser frame.".to_owned());
        }
        let mut rgba = Vec::with_capacity((frame.width as usize) * (frame.height as usize) * 4);
        for px in frame.bgra.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                &rgba,
                frame.width,
                frame.height,
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|e| e.to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(path, &png).map_err(|e| e.to_string())?;
        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "width": frame.width,
            "height": frame.height,
            "bytes": png.len(),
        }))
    }

    fn toggle_vault_logins_popover(&mut self, allow_unlock: bool, cx: &mut Context<'_, Self>) {
        if !allow_unlock && self.vault_logins.open {
            self.vault_logins.open = false;
            cx.notify();
            return;
        }
        self.vault_logins.open = true;
        self.vault_logins.loading = true;
        self.vault_logins.error = None;
        self.vault_logins.feedback = None;
        // One Vault card at a time: the picker under a field gives way to the toolbar's.
        self.inline_logins.close();
        cx.notify();

        let task = Self::lookup_vault_logins(self.current_url(), allow_unlock);
        cx.spawn(async move |this, cx| {
            let resp = Self::logins_or_error(task.await);
            let _ = this.update(cx, |panel, cx| {
                panel.vault_logins.loading = false;
                panel.vault_logins.status = Some(resp.status);
                panel.vault_logins.icons.update(&resp.items);
                panel.vault_logins.items = resp.items;
                panel.vault_logins.error = resp.error;
                cx.notify();
            });
        })
        .detach();
    }

    /// Lists the Vault logins of `url` off the UI thread. The toolbar popover and the inline
    /// picker both look up this way.
    #[cfg(not(any(test, feature = "test-support")))]
    fn lookup_vault_logins(
        url: String,
        allow_unlock: bool,
    ) -> tokio::task::JoinHandle<VaultLoginsResponse> {
        conn_ui::RT.spawn(async move {
            inline::bounded_lookup(
                allow_unlock,
                VaultClient::new().list_logins(&url, allow_unlock),
            )
            .await
        })
    }

    /// Tests never reach the real Vault: canned answers by host.
    #[cfg(any(test, feature = "test-support"))]
    fn lookup_vault_logins(
        url: String,
        allow_unlock: bool,
    ) -> tokio::task::JoinHandle<VaultLoginsResponse> {
        let hangs = inline::stub_hangs(&url);
        let task = conn_ui::RT.spawn(async move {
            inline::bounded_lookup(allow_unlock, inline::stub_lookup(url, allow_unlock)).await
        });
        if hangs { task } else { inline::answered(task) }
    }

    /// Reads one field of a Vault login off the UI thread.
    #[cfg(not(any(test, feature = "test-support")))]
    fn lookup_vault_fill(
        url: String,
        origin: String,
        item_id: String,
        field: VaultLoginField,
    ) -> tokio::task::JoinHandle<VaultLoginFillLookup> {
        conn_ui::RT.spawn(async move {
            VaultClient::new()
                .login_credential(&url, &origin, &item_id, field)
                .await
        })
    }

    /// Tests never reach the real Vault: canned answers by login id.
    #[cfg(any(test, feature = "test-support"))]
    fn lookup_vault_fill(
        _url: String,
        _origin: String,
        item_id: String,
        _field: VaultLoginField,
    ) -> tokio::task::JoinHandle<VaultLoginFillLookup> {
        inline::answered(conn_ui::RT.spawn(async move { inline::stub_fill(&item_id) }))
    }

    /// A lookup that could not run reads as a Vault error.
    fn logins_or_error(
        outcome: Result<VaultLoginsResponse, tokio::task::JoinError>,
    ) -> VaultLoginsResponse {
        outcome.unwrap_or_else(|err| VaultLoginsResponse {
            status: VaultLoginsStatus::Error,
            items: Vec::new(),
            error: Some(err.to_string()),
        })
    }

    fn fill_vault_login(
        &mut self,
        item_id: String,
        field: VaultLoginField,
        cx: &mut Context<'_, Self>,
    ) {
        self.fill_vault_fields(item_id, vec![field], false, cx);
    }

    /// Fills `fields` of the page from one Vault login, one field at a time like upstream: Vault reads
    /// each value and the panel inserts it, and a field that cannot fill stops the rest.
    /// `inline` says the picker under a field asked, so a failure shows there.
    fn fill_vault_fields(
        &mut self,
        item_id: String,
        fields: Vec<VaultLoginField>,
        inline: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let page_url = self.current_url();

        let Some(expected_origin) = https_origin(&page_url) else {
            self.report_fill_failure("Autofill requires an HTTPS page.".to_owned(), inline);
            cx.notify();
            return;
        };
        // Vault answers asynchronously: its value goes only into the document it was asked for,
        // in the host session it was asked in.
        let binding = self.fill_binding(&expected_origin);
        cx.spawn(async move |this, cx| {
            for field in fields {
                let task = Self::lookup_vault_fill(
                    page_url.clone(),
                    expected_origin.clone(),
                    item_id.clone(),
                    field,
                );
                let outcome = task.await;
                let origin = expected_origin.clone();
                let binding = binding.clone();
                let step = this.update(cx, |panel, cx| {
                    let step =
                        panel.apply_fill_lookup(field, &origin, binding.as_ref(), outcome, inline);
                    cx.notify();
                    step
                });
                let proceed = match step {
                    Ok(FillStep::Done(filled)) => filled,
                    Ok(FillStep::Fill(job)) => {
                        let result = cx
                            .background_executor()
                            .spawn(async move { job.run() })
                            .await;
                        matches!(
                            this.update(cx, |panel, cx| {
                                let filled = panel.finish_fill(field, result, inline);
                                cx.notify();
                                filled
                            }),
                            Ok(true)
                        )
                    }
                    Err(_) => false,
                };
                if !proceed {
                    break;
                }
            }
        })
        .detach();
    }

    /// The document a fill for `expected_origin` would go into now, in this host session.
    fn fill_binding(&self, expected_origin: &str) -> Option<FillBinding> {
        let guard = self.view.borrow();
        let view = guard.as_ref()?;
        let (document, origin) = view.document()?;
        (origin == expected_origin).then(|| FillBinding {
            host_generation: view.host_generation(),
            page: view.page_id(),
            document,
            expected_origin: origin,
        })
    }

    /// Acts on one field's Vault lookup: a value goes to the host's atomic fill only while the
    /// page still shows the document (of the same host session) the fill was asked for.
    fn apply_fill_lookup(
        &mut self,
        field: VaultLoginField,
        expected_origin: &str,
        binding: Option<&FillBinding>,
        outcome: Result<VaultLoginFillLookup, tokio::task::JoinError>,
        inline: bool,
    ) -> FillStep {
        match outcome {
            Ok(VaultLoginFillLookup::Value(secret)) => {
                let live_url = self.current_url();
                if https_origin(&live_url).as_deref() != Some(expected_origin) {
                    self.report_fill_failure("Page origin changed before fill.".to_owned(), inline);
                    return FillStep::Done(false);
                }
                #[cfg(any(test, feature = "test-support"))]
                self.filled.borrow_mut().push(field);
                if self.view.borrow().is_none() {
                    // No Chromium view to fill, as in tests: the lookup itself succeeded.
                    return FillStep::Done(conn_ui::in_test());
                }
                let current = self.fill_binding(expected_origin);
                if !fill_binding_holds(binding, current.as_ref()) {
                    self.report_fill_failure("The page changed before fill.".to_owned(), inline);
                    return FillStep::Done(false);
                }
                let control = self.view.borrow().as_ref().and_then(BrowserView::control);
                let (Some(control), Some(binding)) = (control, binding.cloned()) else {
                    self.report_fill_failure("Could not fill from Vault.".to_owned(), inline);
                    return FillStep::Done(false);
                };
                return FillStep::Fill(FillJob {
                    control,
                    binding,
                    field: credential_field(field),
                    secret: conn_web_proto::CredentialSecret::new(secret),
                });
            }
            Ok(VaultLoginFillLookup::OriginMismatch) => {
                self.report_fill_failure("Page origin mismatch.".to_owned(), inline);
            }
            Ok(VaultLoginFillLookup::Denied) => {
                self.report_fill_failure("Vault unlock cancelled.".to_owned(), inline);
            }
            Ok(VaultLoginFillLookup::NoValue) => {
                self.report_fill_failure(format!("Login has no {}.", field.as_str()), inline);
            }
            Ok(VaultLoginFillLookup::ItemNotFound) => {
                self.report_fill_failure("Login item not found.".to_owned(), inline);
            }
            Ok(_) | Err(_) => {
                self.report_fill_failure("Could not fill from Vault.".to_owned(), inline);
            }
        }
        FillStep::Done(false)
    }

    /// Says what the host's fill did. Returns `true` when the value went in.
    fn finish_fill(
        &mut self,
        field: VaultLoginField,
        result: Result<conn_web_proto::FillCredentialOutcome, String>,
        inline: bool,
    ) -> bool {
        use conn_web_proto::FillCredentialOutcome as Outcome;
        let message = match result {
            Ok(Outcome::Filled { .. }) => {
                if !inline {
                    self.vault_logins.feedback = Some(format!("Filled {}.", field.as_str()));
                    self.vault_logins.open = false;
                }
                return true;
            }
            Ok(Outcome::OriginMismatch | Outcome::DocumentChanged) => {
                "The page changed before fill.".to_owned()
            }
            Ok(Outcome::FieldNotFound) => format!("No {} field to fill.", field.as_str()),
            Ok(Outcome::IncompatibleField) => {
                format!("This field can't take the {}.", field.as_str())
            }
            Ok(_) | Err(_) => "Could not fill from Vault.".to_owned(),
        };
        self.report_fill_failure(message, inline);
        false
    }

    // ── Dialogs, pickers, DevTools and the page's end, from the host ───────────────────────

    /// A JavaScript dialog the user answers: shown at the next draw, which has the window.
    fn show_page_dialog(&mut self, dialog: DialogRequest, cx: &mut Context<'_, Self>) {
        self.page_dialogs.push_back(dialog);
        cx.notify();
    }

    /// Answers a page dialog, if the page that opened it is still the tab's.
    fn reply_page_dialog(
        &self,
        page: conn_web_proto::PageId,
        dialog: conn_web_proto::DialogId,
        accept: bool,
        text: Option<String>,
    ) {
        if let Some(view) = self.view.borrow().as_ref().filter(|v| v.page_id() == page) {
            view.reply_dialog(dialog, accept, text);
        }
    }

    fn open_page_dialogs(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        while let Some(dialog) = self.page_dialogs.pop_front() {
            let (level, message, answers): (_, String, &[&str]) = match &dialog.kind {
                conn_web_proto::DialogKind::Alert { message } => {
                    (gpui_kit::PromptLevel::Info, message.clone(), &["OK"])
                }
                conn_web_proto::DialogKind::Confirm { message } => (
                    gpui_kit::PromptLevel::Info,
                    message.clone(),
                    &["OK", "Cancel"],
                ),
                conn_web_proto::DialogKind::BeforeUnload { is_reload } => (
                    gpui_kit::PromptLevel::Warning,
                    if *is_reload {
                        "Reload this page? Changes you made may not be saved.".to_owned()
                    } else {
                        "Leave this page? Changes you made may not be saved.".to_owned()
                    },
                    &[if *is_reload { "Reload" } else { "Leave" }, "Cancel"],
                ),
                conn_web_proto::DialogKind::Prompt {
                    message,
                    default_text,
                } => {
                    let input = cx.new(|cx| {
                        let mut state = InputState::new(window, cx);
                        state.set_value(default_text.clone(), window, cx);
                        state
                    });
                    // A prompt still open is cancelled by the next.
                    if let Some(previous) = self.prompt_dialog.take() {
                        self.reply_page_dialog(previous.page, previous.id, false, None);
                    }
                    self.prompt_dialog = Some(PromptDialog {
                        page: dialog.page,
                        id: dialog.id,
                        origin: dialog.origin.clone(),
                        message: message.clone(),
                        input,
                    });
                    continue;
                }
            };
            let detail = format!("{} says", dialog.origin);
            let answer = window.prompt(level, &message, Some(&detail), answers, cx);
            let (page, id) = (dialog.page, dialog.id);
            cx.spawn(async move |this, cx| {
                // Closing the prompt without a choice cancels.
                let accept = answer.await == Ok(0);
                let _ = this.update(cx, |panel, _| {
                    panel.reply_page_dialog(page, id, accept, None)
                });
            })
            .detach();
        }
    }

    /// Answers the open `prompt()`.
    fn answer_prompt(&mut self, accept: bool, cx: &mut Context<'_, Self>) {
        let Some(prompt) = self.prompt_dialog.take() else {
            return;
        };
        let text = accept.then(|| prompt.input.read(cx).value().to_string());
        self.reply_page_dialog(prompt.page, prompt.id, accept, text);
        cx.notify();
    }

    fn render_prompt_dialog(&self, cx: &mut Context<'_, Self>) -> Option<gpui_kit::AnyElement> {
        let prompt = self.prompt_dialog.as_ref()?;
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let bg = to_hsla(self.tokens.shell_field);
        let border = to_hsla(self.tokens.shell_divider_header);
        let button =
            |id: &'static str, label: &'static str, accept: bool, cx: &mut Context<'_, Self>| {
                div()
                    .id(id)
                    .test_support()
                    .a11y_button(id, label)
                    .px(px(10.0))
                    .py(px(2.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(border)
                    .cursor_pointer()
                    .child(label)
                    .on_click(cx.listener(move |panel, _, _, cx| panel.answer_prompt(accept, cx)))
            };
        // In the Vault logins' layer and drawn after them: the page waits for this answer.
        Some(
            conn_ui::overlay::deferred(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        v_flex()
                            .id("browser.prompt")
                            .test_support()
                            .a11y_group("browser.prompt", "Page prompt")
                            .w(px(360.0))
                            .p(px(12.0))
                            .gap(px(8.0))
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(border)
                            .bg(bg)
                            .text_size(px(13.0))
                            .line_height(px(20.0))
                            .text_color(fg)
                            .floating_surface()
                            .child(
                                div()
                                    .text_color(muted)
                                    .child(format!("{} says", prompt.origin)),
                            )
                            .child(prompt.message.clone())
                            .child(Input::new(&prompt.input))
                            .child(
                                h_flex()
                                    .justify_end()
                                    .gap(px(8.0))
                                    .child(button("browser.prompt.cancel", "Cancel", false, cx))
                                    .child(button("browser.prompt.ok", "OK", true, cx)),
                            )
                            .child(conn_ui::overlay::sheet_guard()),
                    ),
            )
            .with_priority(chrome::PANEL_POPOVER_LAYER_PRIORITY)
            .into_any_element(),
        )
    }

    /// An upload picker the user answers, or a download's save picker. The host shows no
    /// window: Conn's own panels do, and an unanswered one is cancelled.
    fn show_page_picker(&mut self, picker: PickerRequest, cx: &mut Context<'_, Self>) {
        let page = picker.page;
        let id = picker.id;
        let reply = move |this: gpui_kit::WeakEntity<Self>,
                          paths: Vec<String>,
                          cx: &mut gpui_kit::AsyncApp| {
            let _ = this.update(cx, |panel: &mut Self, _| {
                if let Some(view) = panel.view.borrow().as_ref().filter(|v| v.page_id() == page) {
                    view.reply_picker(id, paths);
                }
            });
        };
        match picker.mode {
            conn_web_proto::PickerMode::Save => {
                let directory = std::env::var_os("HOME")
                    .map(|home| std::path::PathBuf::from(home).join("Downloads"))
                    .filter(|folder| folder.is_dir())
                    .unwrap_or_else(std::env::temp_dir);
                let name = picker.default_name.unwrap_or_else(|| "download".to_owned());
                let prompt = cx.prompt_for_new_path(&directory, Some(&name));
                cx.spawn(async move |this, cx| {
                    let paths = match prompt.await {
                        Ok(Ok(Some(path))) => vec![path.to_string_lossy().into_owned()],
                        _ => Vec::new(),
                    };
                    reply(this, paths, cx);
                })
                .detach();
            }
            mode => {
                let prompt = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                    files: mode != conn_web_proto::PickerMode::OpenFolder,
                    directories: mode == conn_web_proto::PickerMode::OpenFolder,
                    multiple: mode == conn_web_proto::PickerMode::OpenMultiple,
                    prompt: Some("Upload".into()),
                });
                cx.spawn(async move |this, cx| {
                    let paths = match prompt.await {
                        Ok(Ok(Some(paths))) => paths
                            .iter()
                            .map(|path| path.to_string_lossy().into_owned())
                            .collect(),
                        _ => Vec::new(),
                    };
                    reply(this, paths, cx);
                })
                .detach();
            }
        }
    }

    /// The DevTools companion attached, painted or closed.
    fn devtools_event(&mut self, event: DevToolsEvent, cx: &mut Context<'_, Self>) {
        match event {
            DevToolsEvent::Attached => {
                let focused = self.devtools_window.is_some_and(|handle| {
                    handle
                        .update(cx, |_, window, _| window.activate_window())
                        .is_ok()
                });
                if !focused {
                    self.devtools_window =
                        crate::devtools_window::DevToolsWindow::open(self.view.clone(), cx);
                }
            }
            DevToolsEvent::Frame => {
                if let Some(handle) = self.devtools_window {
                    let _ = handle.update(cx, |_, _, cx| cx.notify());
                }
            }
            DevToolsEvent::Closed => self.close_devtools_window(cx),
        }
    }

    fn close_devtools_window(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(handle) = self.devtools_window.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    /// The page closed under the tab: it crashed, or the host died or shut down. The tab shows
    /// why; Reload makes a new page (and starts a new host if it must).
    fn page_closed(&mut self, reason: CloseReason, cx: &mut Context<'_, Self>) {
        self.hit_tester.borrow_mut().take();
        self.host_handle.set_control(None);
        self.passkeys.cancel();
        self.page_dialogs.clear();
        self.prompt_dialog = None;
        self.context_menu = None;
        self.close_devtools_window(cx);
        // Already closed in the host: dropping it sends nothing.
        self.view.borrow_mut().take();
        self.applied_hidden.set(None);
        self.applied_frame_rate.set(None);
        self.phase = RuntimePhase::Failed(match reason {
            CloseReason::Crashed => {
                "The page stopped unexpectedly. Reload to open it again.".into()
            }
            CloseReason::HostShutdown => "The browser was shut down.".into(),
            CloseReason::Closed | CloseReason::Evicted => "The page was closed.".into(),
        });
        cx.notify();
    }

    /// Says why a fill did not happen: in the picker that asked, else in the toolbar popover.
    fn report_fill_failure(&mut self, message: String, inline: bool) {
        if inline {
            self.inline_logins.fail(&message);
        } else {
            self.vault_logins.feedback = Some(message);
        }
    }

    // ── Inline Vault login suggestions under a focused sign-in field ──────────────────────

    /// The page reported its focused sign-in field (or that none is). Only an HTTPS page on
    /// screen gets a picker.
    fn on_inline_event(&mut self, event: InlineEvent, cx: &mut Context<'_, Self>) {
        if !self.visible.get() || https_origin(&self.current_url()).is_none() {
            self.inline_logins.reset();
        } else if self.inline_logins.apply_event(&event) {
            self.refresh_inline_logins(false, cx);
        }
        cx.notify();
    }

    /// Looks up the page's Vault logins for the picker, unless a lookup is running. An unlock
    /// asks Vault to prompt.
    fn refresh_inline_logins(&mut self, allow_unlock: bool, cx: &mut Context<'_, Self>) {
        let url = self.current_url();
        if https_origin(&url).is_none() {
            return;
        }
        let Some(generation) = self.inline_logins.begin_lookup(allow_unlock) else {
            return;
        };
        let task = Self::lookup_vault_logins(url, allow_unlock);
        cx.spawn(async move |this, cx| {
            let response = Self::logins_or_error(task.await);
            let _ = this.update(cx, |panel, cx| {
                if panel.inline_logins.finish_lookup(generation, response) {
                    cx.notify();
                }
            });
        })
        .detach();

        // A timer of the panel's own, in case the lookup never comes back at all (its task is
        // gone, or the runtime is stuck): the picker then shows an error to retry from, never
        // "Loading…" for good.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(inline::watchdog_delay(allow_unlock))
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.inline_logins.expire_lookup(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Runs what a picker row does. A pick closes the picker and fills the page's sign-in
    /// fields; Unlock asks Vault again with a prompt.
    fn run_inline_action(&mut self, action: RowAction, cx: &mut Context<'_, Self>) {
        match action {
            RowAction::Fill(item_id) => {
                let fields = self.inline_logins.fields_to_fill();
                self.inline_logins.close();
                self.dismiss_inline_in_page();
                self.fill_vault_fields(item_id, fields, true, cx);
            }
            RowAction::Unlock => self.refresh_inline_logins(true, cx),
        }
        cx.notify();
    }

    /// A plain key while the picker may be up. Returns `true` when the picker took it and the
    /// page must not see it. Escape closes the picker and still reaches the page, as in upstream.
    fn handle_inline_key(&mut self, key: &str, cx: &mut Context<'_, Self>) -> bool {
        match self.inline_logins.handle_key(key) {
            KeyOutcome::Pass => false,
            KeyOutcome::Handled => {
                cx.notify();
                true
            }
            KeyOutcome::Run(action) => {
                self.run_inline_action(action, cx);
                true
            }
            KeyOutcome::Dismissed => {
                cx.notify();
                false
            }
        }
    }

    /// Tells the page's watcher the picker is closed, so it stays closed for this field.
    fn dismiss_inline_in_page(&self) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(
                "window.__CONN_GPUI_OVERLAY_BRIDGE__?.dismissCredentialInline?.(false);",
            );
        }
    }

    fn choose_inline_row(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(action) = self.inline_logins.action(index) {
            self.run_inline_action(action, cx);
        }
    }

    /// A press outside the picker. A press on the field itself reopens it through the page's
    /// own focus report, so the page is not told.
    fn dismiss_inline_picker(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.inline_logins.shown() {
            self.inline_logins.close();
            cx.notify();
        }
    }

    /// The picker under the focused field, when there is one to show.
    fn render_inline_logins_picker(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if !self.inline_logins.shown()
            || !self.visible.get()
            || self.vault_logins.open
            || self.context_menu.is_some()
        {
            return None;
        }
        let view = self.last_bounds.get()?;
        let field = inline::anchor_rect(self.inline_logins.anchor()?, view);
        let size = self.inline_logins.size(field, view);
        let origin = inline::picker_origin(field, size, view);
        let actions = PickerActions {
            choose: Self::choose_inline_row,
            dismiss: Self::dismiss_inline_picker,
        };
        let icon = self.inline_logins.icon_for(&self.current_url());
        Some(inline::render_picker(
            &self.inline_logins,
            origin,
            size,
            &self.tokens,
            icon.as_ref(),
            &actions,
            cx,
        ))
    }

    /// Shows or hides the browser panel. When hidden, CEF stops painting; when
    /// shown again, painting resumes without reloading.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        if self.visible.get() != visible {
            self.visible.set(visible);
            apply_hidden(&self.view, &self.applied_hidden, !visible);
            if visible {
                self.prewarm_runtime(cx);
                if self.host_script_pending {
                    self.inject_host_script();
                }
                if self.load_injection_pending {
                    self.inject_after_load();
                }
            } else {
                self.context_menu = None;
                self.inline_logins.reset();
                // Vault offers nothing for a page that is off screen. A ceremony the person started
                // goes on.
                self.passkeys.cancel_conditional();
                annotator_surfaces::remove(&self.annotator_id);
            }
            cx.notify();
        }
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-web-toolbar")]
        self.laravel_toolbar
            .update(cx, |bar, cx| bar.set_tokens(tokens.clone(), cx));
        self.tokens = tokens;
        cx.notify();
    }

    /// Navigates to `url`, retrying startup if Chromium is unavailable.
    pub fn navigate(&mut self, url: impl Into<String>, cx: &mut Context<'_, Self>) {
        self.load(url, Navigation::User, cx);
    }

    /// Loads the address of a tab that comes back: restored at startup, or made again after its
    /// browser was closed. The user opened nothing, so this records no visit and follows no title.
    pub fn restore(&mut self, url: impl Into<String>, cx: &mut Context<'_, Self>) {
        self.load(url, Navigation::Restore, cx);
    }

    /// Goes where another Mac moved this tab. A page with typed text stays: loading over it would
    /// lose the text.
    pub fn follow(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        if self.leaving.is_none() && same_address(&normalize_url(url), &self.current_url()) {
            self.page_use.follow();
            self.moved_to = None;
        } else if self.has_unsaved_text() {
            self.page_use.stay_behind();
            self.moved_to = Some(normalize_url(url));
        } else {
            self.restore(url, cx);
        }
    }

    /// Where the page is or was asked to go, with its title. Until the asked-for page starts, the
    /// view still names the one before it.
    fn place(&self) -> (String, String) {
        let shown = self.current_url();
        if self.leaving.as_ref() == Some(&shown) {
            let title = conn_state::browser_tab_title("", &self.url);
            return (self.url.clone(), title);
        }
        (shown, self.tab_title())
    }

    /// What the page shows. `None` for a blank page, and for one that stayed behind while another
    /// Mac moved its tab on.
    #[must_use]
    pub fn note(&self) -> Option<PageNote> {
        if self.page_use.is_left_behind() {
            return None;
        }
        let (url, title) = self.place();
        (!is_blank_page(&url)).then(|| PageNote {
            url,
            title,
            asked: self.asked,
            used: self.page_use.is_used(),
        })
    }

    /// Whether the user or an agent here used this page.
    #[must_use]
    pub fn is_used(&self) -> bool {
        self.page_use.is_used()
    }

    /// The address this tab comes back with once its page is gone. Typed text goes with the page,
    /// so a page that stayed behind for it comes back where its tab is.
    #[must_use]
    pub fn saved_url(&self) -> String {
        self.moved_to.clone().unwrap_or_else(|| self.place().0)
    }

    /// The user used the page. The host hears of the first time, when the tab becomes theirs.
    fn use_page(&mut self, first: bool, cx: &mut Context<'_, Self>) {
        if first {
            cx.emit(BrowserTabEvent::AddressChanged);
        }
    }

    /// Whether closing this tab could lose text typed into its page.
    #[must_use]
    pub fn has_unsaved_text(&self) -> bool {
        self.page_use.is_unsaved()
            || self
                .handover_page()
                .is_some_and(|page| crate::handover_queue::may_hold_text(page.page))
    }

    /// Whether the page holds typed text now, for GO: what the queue still gets is its own to tell.
    #[must_use]
    pub fn holds_text(&self) -> bool {
        self.page_use.is_unsaved()
            || self
                .handover_page()
                .is_some_and(|page| crate::handover_queue::holds_text(page.page))
    }

    fn forget_text(&self) {
        if let Some(page) = self.handover_page() {
            crate::handover_queue::forget_text(page.page);
        }
    }

    /// Stands in for typing into the page, which a test has no view for.
    #[cfg(any(test, feature = "test-support"))]
    pub fn type_text_for_test(&mut self) {
        self.page_use.type_text();
    }

    /// Shows the menu Chromium asks for on a right-click, as the view's callback does.
    /// The page asks `prompt(message)`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_prompt_for_test(
        &mut self,
        message: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.prompt_dialog = Some(PromptDialog {
            page: conn_web_proto::PageId(1),
            id: conn_web_proto::DialogId(1),
            origin: "http://bridged.test".to_owned(),
            message: message.to_owned(),
            input: cx.new(|cx| InputState::new(window, cx)),
        });
        cx.notify();
    }

    /// The text in the open prompt; `None` once it is answered.
    #[cfg(any(test, feature = "test-support"))]
    pub fn prompt_text_for_test(&self, cx: &gpui_kit::App) -> Option<String> {
        let prompt = self.prompt_dialog.as_ref()?;
        Some(prompt.input.read(cx).value().to_string())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn open_context_menu_for_test(
        &mut self,
        request: conn_web::ContextMenuRequest,
        cx: &mut Context<'_, Self>,
    ) {
        self.context_menu = Some(OpenMenu::new(request));
        cx.notify();
    }

    /// Stands in for the page's title changing to `title`, which a test has no view for.
    #[cfg(any(test, feature = "test-support"))]
    pub fn title_changed_for_test(&mut self, title: &str, cx: &mut Context<'_, Self>) {
        self.title_for_test = Some(title.to_owned());
        self.report_title(cx);
    }

    /// Stands in for a click in the page.
    #[cfg(any(test, feature = "test-support"))]
    pub fn click_for_test(&mut self, cx: &mut Context<'_, Self>) {
        let first = self.page_use.touch();
        self.use_page(first, cx);
    }

    /// Stands in for the page's committed address changing to `url`, a late callback included.
    #[cfg(any(test, feature = "test-support"))]
    pub fn address_changed_for_test(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        self.leaving = None;
        url.clone_into(&mut self.url);
        self.report_title(cx);
    }

    fn load(&mut self, url: impl Into<String>, source: Navigation, cx: &mut Context<'_, Self>) {
        let target = normalize_url(&url.into());
        #[cfg(any(test, feature = "test-support"))]
        {
            self.loads_for_test += 1;
        }
        trace_browser(&format!(
            "navigate scheme={} ({source:?}, runtime {:?}, view {})",
            conn_web::trace_scheme(&target),
            runtime_warmup::state(),
            if self.view.borrow().is_some() {
                "ready"
            } else {
                "not yet"
            }
        ));
        match source {
            // The address bar, a Recently used row and an Open URL route all arrive here: the
            // address is recorded now, so a dev server that is down is still one click away.
            // Back, forward, reload and the warm start do not pass through here.
            Navigation::User => {
                if let Some(visit) = self.visits.opened(&target, now_ms()) {
                    self.record_visit(&visit);
                }
            }
            // A restored tab's address is Chromium's final URL (a redirect, an auth callback), so
            // it is neither a visit nor an address whose title follows.
            Navigation::Restore => self.visits.restored(),
        }
        self.page_use = match source {
            Navigation::User => {
                self.asked = self.asked.wrapping_add(1);
                PageUse::opened_here()
            }
            Navigation::Restore => PageUse::default(),
        };
        self.forget_text();
        self.moved_to = None;
        self.leaving = self.view.borrow().as_ref().map(BrowserView::url);
        self.url = target;
        self.user_load = true;
        self.context_menu = None;
        self.ensure_runtime_and_load(cx);
        self.report_title(cx);
    }

    /// Diagnostic state for the automation hook.
    #[cfg(feature = "automation")]
    pub fn automation_state(&self) -> serde_json::Value {
        let view = self.view.borrow();
        serde_json::json!({
            "phase": format!("{:?}", self.phase),
            "hasView": view.is_some(),
            "target": self.url,
            "url": view.as_ref().map(BrowserView::url),
            "title": view.as_ref().map(BrowserView::title),
            "visible": self.visible.get(),
            "frameGeneration": view.as_ref().map(BrowserView::frame_generation),
            "bounds": self.last_bounds.get().map(|b| [b.x, b.y, b.width, b.height]),
        })
    }

    /// Returns the active document title reported by CEF, or an empty string
    /// when no page is loaded.
    #[must_use]
    pub fn title(&self) -> String {
        self.view
            .borrow()
            .as_ref()
            .map_or_else(String::new, BrowserView::title)
    }

    pub fn go_back(&mut self, cx: &mut Context<'_, Self>) {
        self.visits.left();
        self.user_load = true;
        let first = self.page_use.touch();
        self.use_page(first, cx);
        if let Some(view) = self.view.borrow().as_ref() {
            view.go_back();
            cx.notify();
        }
    }

    pub fn go_forward(&mut self, cx: &mut Context<'_, Self>) {
        self.visits.left();
        self.user_load = true;
        let first = self.page_use.touch();
        self.use_page(first, cx);
        if let Some(view) = self.view.borrow().as_ref() {
            view.go_forward();
            cx.notify();
        }
    }

    pub fn reload(&mut self, cx: &mut Context<'_, Self>) {
        let url = self.current_url();
        self.visits.retried(&url, now_ms());
        self.user_load = true;
        let first = self.page_use.touch();
        self.use_page(first, cx);
        if let Some(view) = self.view.borrow().as_ref() {
            view.reload();
            cx.notify();
        } else {
            self.ensure_runtime_and_load(cx);
        }
    }

    pub fn stop_loading(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(view) = self.view.borrow().as_ref() {
            if let Some(cdp) = view.cdp() {
                cdp.send("Page.stopLoading", serde_json::json!({}), Box::new(|_| {}));
            } else {
                view.execute_javascript("window.stop()");
            }
            cx.notify();
        }
    }

    pub fn open_dev_tools(&self) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.show_dev_tools(None);
        }
    }

    /// Whether a page the user asked for is loading, from CEF's loading state. The first
    /// `about:blank` and the page of a warm start are not: the warm-up shows in the page area and
    /// never on the reload button.
    fn is_loading(&self) -> bool {
        self.user_load
            && self
                .view
                .borrow()
                .as_ref()
                .is_some_and(|view| view.is_loading() && !is_blank_page(&view.url()))
    }

    fn can_go_back(&self) -> bool {
        self.view
            .borrow()
            .as_ref()
            .is_some_and(BrowserView::can_go_back)
    }

    fn can_go_forward(&self) -> bool {
        self.view
            .borrow()
            .as_ref()
            .is_some_and(BrowserView::can_go_forward)
    }

    /// Loads `self.url`. Before the view exists this only keeps the address: the view is made on
    /// it as soon as Chromium runs, so typing never waits for the runtime.
    fn ensure_runtime_and_load(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.load_url(&self.url);
            if self.visible.get() {
                apply_hidden(&self.view, &self.applied_hidden, false);
            }
            cx.notify();
            return;
        }
        let running = super::isolated_surface::runtime_running(cx);
        if runtime_warmup::disabled() && !running {
            // Counted, so tests see that a load is a first use; it starts nothing here.
            runtime_warmup::begin(cx);
            self.phase = RuntimePhase::Failed("Chromium is turned off in this run".into());
            cx.notify();
            return;
        }

        if running {
            self.phase = RuntimePhase::Running;
            self.maybe_create_view_deferred(cx);
        } else {
            // The launch warm-up is normally under way; this joins it, or retries after a failure.
            runtime_warmup::begin(cx);
            self.phase = runtime_phase(&runtime_warmup::state());
            self.poll_runtime_ready(cx);
        }
        cx.notify();
    }

    /// Joins the runtime warm-up when the Browser tab shows, so the view exists by the first
    /// address typed. Tests never show this panel, and `CONN_GPUI_NO_CEF=1` keeps CEF off.
    fn prewarm_runtime(&mut self, cx: &mut Context<'_, Self>) {
        if runtime_warmup::disabled() || self.view.borrow().is_some() {
            return;
        }
        self.ensure_runtime_and_load(cx);
    }

    /// Follows the warm-up (download, helpers, start) until Chromium runs or fails, showing its
    /// progress in the page area. The toolbar is never gated by this.
    fn poll_runtime_ready(&mut self, cx: &mut Context<'_, Self>) {
        if self.polling_runtime {
            return;
        }
        self.polling_runtime = true;
        cx.spawn(async move |this, cx| {
            let mut starting_since: Option<std::time::Instant> = None;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
                let state = runtime_warmup::state();
                let failure = runtime_warmup::failure();
                let finished = match (&state, failure) {
                    (WebRuntimeState::Running, _) => Some(RuntimePhase::Running),
                    (_, Some(why)) => Some(RuntimePhase::Failed(why)),
                    (WebRuntimeState::Failed(why), None) if !runtime_warmup::active() => {
                        Some(RuntimePhase::Failed(why.clone()))
                    }
                    (WebRuntimeState::Starting, None)
                        if starting_since
                            .get_or_insert_with(std::time::Instant::now)
                            .elapsed()
                            > Duration::from_secs(60) =>
                    {
                        Some(RuntimePhase::Failed(
                            "timed out waiting for Chromium to start".into(),
                        ))
                    }
                    _ => None,
                };
                let alive = this.update(cx, |panel, cx| {
                    let phase = finished.clone().unwrap_or_else(|| runtime_phase(&state));
                    let ready = matches!(phase, RuntimePhase::Running);
                    if panel.phase != phase {
                        panel.phase = phase;
                        cx.notify();
                    }
                    if finished.is_some() {
                        panel.polling_runtime = false;
                        if ready {
                            panel.maybe_create_view_deferred(cx);
                        }
                    }
                });
                if alive.is_err() || finished.is_some() {
                    break;
                }
            }
        })
        .detach();
    }

    fn maybe_create_view_deferred(&self, cx: &mut Context<'_, Self>) {
        if self.view.borrow().is_some() || self.creating_view.get() {
            return;
        }
        let Some(bounds) = self.last_bounds.get() else {
            return;
        };
        if bounds.width < 1.0 || bounds.height < 1.0 {
            return;
        }

        self.creating_view.set(true);
        let url = self.url.clone();
        let initial_scheme = self.color_scheme;
        let view_slot = self.view.clone();
        let hit_tester_slot = self.hit_tester.clone();
        let annotator = self.annotator_state.clone();
        let creating_flag = self.creating_view.clone();
        let last_bounds = self.last_bounds.clone();
        let last_scale = self.last_scale.clone();
        let visible = self.visible.clone();
        let view_while_hidden = self.view_while_hidden.clone();
        let reattach = self.reattach.clone();
        let applied_hidden = self.applied_hidden.clone();
        let applied_frame_rate = self.applied_frame_rate.clone();
        let host_handle = self.host_handle.clone();
        let passkey_token = self.passkey_token.clone();
        let stamp = self.visits.load_stamp();
        let entity = cx.entity().downgrade();

        // Defer BrowserView creation until after GPUI finishes the current frame.
        cx.defer(move |cx| {
            // A tab closed or hidden since the frame gets no Chromium view: nothing would close it.
            // The automation hook's page is the exception; the cap closes it like any other.
            let wanted = visible.get() || view_while_hidden.get();
            if view_slot.borrow().is_some() || entity.upgrade().is_none() || !wanted {
                creating_flag.set(false);
                return;
            }
            let rect = last_bounds.get().unwrap_or(bounds);
            let scale = last_scale.get().max(1.0);
            let began = std::time::Instant::now();
            // Every Browser tab shares the one Browser profile; no web panel uses it.
            let request = browser_view_request(rect, scale, &url);
            // Only now that the view can be made.
            let left = reattach.take();
            if left.is_some() {
                // A page is taken over out of sight; none is made there in its place.
                view_while_hidden.set(false);
            }
            #[cfg(any(test, feature = "test-support"))]
            let test_opener = cx
                .try_global::<super::isolated_surface::TestViewOpener>()
                .map(|opener| opener.0.clone());
            let finish = move |result: Result<BrowserView, WebError>, cx: &mut gpui_kit::App| {
                creating_flag.set(false);
                trace_browser(&format!("view created in {:?}", began.elapsed()));
                match result {
                    Ok(browser_view) => {
                        // A tab that closed while its page was being made closes the page.
                        if view_slot.borrow().is_some() || entity.upgrade().is_none() {
                            return;
                        }
                        host_handle.set_control(browser_view.control());
                        // Bounded channel (capacity 1) coalesces frame bursts into a
                        // single GPUI repaint with no busy loop when the page is idle.
                        let (wake_tx, mut wake_rx) = tokio::sync::mpsc::channel::<()>(1);
                        let wake_cb = move || {
                            let _ = wake_tx.try_send(());
                        };
                        browser_view.on_frame(wake_cb);

                        // Each new HTTPS document gets the passkey shim and a token of its own from
                        // the host (a registered template), ahead of the page's scripts.
                        let _ = &passkey_token;

                        // Console + load-end bridge for Laravel toolbar, Vault autofill, passkeys,
                        // and `preview_*` automation.
                        let (overlay_tx, mut overlay_rx) =
                            tokio::sync::mpsc::unbounded_channel::<BrowserOverlayEvent>();
                        let console_tx = overlay_tx.clone();
                        browser_view.on_console_message(move |msg| {
                            let Some(json) = msg.strip_prefix(OVERLAY_RPC_PREFIX) else {
                                return false;
                            };
                            if let Ok(parsed) = serde_json::from_str::<OverlayBridgeMessage>(json) {
                                let ev = match parsed {
                                    OverlayBridgeMessage::WebToolbar {
                                        kind,
                                        data,
                                        url,
                                        document,
                                    } => BrowserOverlayEvent::WebToolbar {
                                        kind,
                                        data,
                                        url,
                                        document,
                                    },
                                    OverlayBridgeMessage::WebToolbarDetails { id, raw } => {
                                        BrowserOverlayEvent::WebToolbarDetails { id, raw }
                                    }
                                    OverlayBridgeMessage::PreviewResult {
                                        request_id,
                                        ok,
                                        value,
                                        error,
                                    } => BrowserOverlayEvent::PreviewResult {
                                        request_id,
                                        ok,
                                        value,
                                        error,
                                    },
                                    OverlayBridgeMessage::Passkey {
                                        token,
                                        op,
                                        id,
                                        mode,
                                        options,
                                        conditional,
                                    } => {
                                        // A malformed request is dropped.
                                        let Some(message) = passkeys::parse_message(
                                            token,
                                            &op,
                                            id,
                                            mode,
                                            options,
                                            conditional,
                                        ) else {
                                            return true;
                                        };
                                        BrowserOverlayEvent::Passkey(message)
                                    }
                                    OverlayBridgeMessage::CredentialInline { event } => {
                                        // Malformed or off-page metadata is dropped.
                                        let Some(event) = inline::parse_inline_event(&event) else {
                                            return true;
                                        };
                                        BrowserOverlayEvent::CredentialInline(event)
                                    }
                                };
                                let _ = console_tx.send(ev);
                            }
                            true
                        });
                        let menu_tx = overlay_tx.clone();
                        browser_view.on_context_menu(move |event| {
                            let _ = menu_tx.send(BrowserOverlayEvent::ContextMenu(event));
                        });
                        let tab_tx = overlay_tx.clone();
                        browser_view.on_open_tab(move |request| {
                            let _ = tab_tx.send(BrowserOverlayEvent::OpenTab(request));
                        });
                        let start_tx = overlay_tx.clone();
                        let response_tx = overlay_tx.clone();
                        let address = annotator.clone();
                        browser_view.on_address_change(move |url| address.address_changed(url));
                        let commit_tx = overlay_tx.clone();
                        browser_view.on_document_commit(move |document, url| {
                            let _ = commit_tx
                                .send(BrowserOverlayEvent::Committed(document, url.to_owned()));
                        });
                        let start = annotator.clone();
                        let start_stamp = stamp.clone();
                        browser_view.on_load_start(move |url| {
                            start.load_started(url);
                            let report = start_stamp.report(LoadSignal::Started);
                            let _ = start_tx.send(BrowserOverlayEvent::LoadStart {
                                url: url.to_owned(),
                                report,
                            });
                        });
                        let error_tx = overlay_tx.clone();
                        let error_stamp = stamp.clone();
                        browser_view.on_load_error(move |error, main_frame| {
                            let report = error_stamp.report(LoadSignal::Failed {
                                error: error.clone(),
                                main_frame,
                            });
                            let _ = error_tx.send(BrowserOverlayEvent::LoadFailed(report));
                        });
                        browser_view.on_toolbar_response(move |response| {
                            let _ =
                                response_tx.send(BrowserOverlayEvent::ToolbarResponse(response));
                        });
                        let favicon_tx = overlay_tx.clone();
                        browser_view.on_favicon(move |page, png| {
                            let _ = favicon_tx.send(BrowserOverlayEvent::Favicon {
                                page: page.to_owned(),
                                png,
                            });
                        });
                        let dialog_tx = overlay_tx.clone();
                        browser_view.on_dialog(move |dialog| {
                            let _ = dialog_tx.send(BrowserOverlayEvent::Dialog(dialog));
                        });
                        let picker_tx = overlay_tx.clone();
                        browser_view.on_picker(move |picker| {
                            let _ = picker_tx.send(BrowserOverlayEvent::Picker(picker));
                        });
                        let devtools_tx = overlay_tx.clone();
                        browser_view.on_devtools(move |event| {
                            let _ = devtools_tx.send(BrowserOverlayEvent::DevTools(event));
                        });
                        let closed_tx = overlay_tx.clone();
                        browser_view.on_closed(move |reason| {
                            let _ = closed_tx.send(BrowserOverlayEvent::Closed(reason));
                        });
                        browser_view.on_load_end(move |url, status| {
                            annotator.address_changed(url);
                            let report = stamp.report(LoadSignal::Finished {
                                url: url.to_owned(),
                                status,
                            });
                            let _ = overlay_tx.send(BrowserOverlayEvent::LoadEnd {
                                url: url.to_owned(),
                                status,
                                report,
                            });
                        });

                        if initial_scheme != conn_panel_proto::ColorScheme::System {
                            apply_color_scheme(&browser_view, initial_scheme);
                        }
                        let hidden = !visible.get();
                        browser_view.set_hidden(hidden);
                        applied_hidden.set(Some(hidden));
                        // A new view paints at the default rate until the next draw matches the display.
                        applied_frame_rate.set(Some(conn_web::DEFAULT_FRAME_RATE));

                        *hit_tester_slot.borrow_mut() =
                            browser_view.cdp().map(annotator_surfaces::cdp_hit_tester);
                        // Load milestones reach CDP listeners (the agent driver waits on them).
                        browser_view.cdp_subscribe(&["Page"]);
                        browser_view.resume_events();
                        if let Some(left) = left {
                            browser_view.note_page_focus(left.focused);
                            crate::handover_queue::deliver_held(&browser_view);
                        }
                        *view_slot.borrow_mut() = Some(browser_view);
                        if let Some(panel) = entity.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel.phase = RuntimePhase::Running;
                                if left.is_some() {
                                    panel.page_taken_over(cx);
                                }
                                panel.wake_task = Some(cx.spawn(async move |this, cx| {
                                    let mut seen_page_state = None;
                                    while wake_rx.recv().await.is_some() {
                                        let alive = this.update(cx, |panel, cx| {
                                            panel.page_woke(&mut seen_page_state, cx);
                                        });
                                        if alive.is_err() {
                                            break;
                                        }
                                    }
                                }));
                                panel.overlay_task = Some(cx.spawn(async move |this, cx| {
                                    while let Some(ev) = overlay_rx.recv().await {
                                        let alive = this.update(cx, |panel, cx| match ev {
                                            BrowserOverlayEvent::CredentialInline(event) => {
                                                panel.on_inline_event(event, cx);
                                            }
                                            BrowserOverlayEvent::Favicon { page, png } => {
                                                // The same icon tiles the page in Recently used.
                                                let kept = favicons::global().set(&page, &png);
                                                if panel.inline_logins.set_icon(&page, png) || kept
                                                {
                                                    cx.notify();
                                                }
                                            }
                                            BrowserOverlayEvent::Passkey(message) => {
                                                panel.on_passkey(message, cx);
                                            }
                                            BrowserOverlayEvent::WebToolbar {
                                                kind,
                                                data,
                                                url,
                                                document,
                                            } => {
                                                #[cfg(feature = "panel-web-toolbar")]
                                                if panel.page_document.is_current(document) {
                                                    let map = data.as_object().cloned();
                                                    panel.laravel_toolbar.update(cx, |bar, cx| {
                                                        match (kind.as_str(), map) {
                                                            ("page", Some(map)) => bar
                                                                .on_page_data(Some(map), &url, cx),
                                                            ("ready", _) => {
                                                                bar.on_page_data(None, &url, cx)
                                                            }
                                                            ("update", Some(map)) => {
                                                                bar.on_page_update(map, cx)
                                                            }
                                                            _ => {}
                                                        }
                                                    });
                                                    cx.notify();
                                                }
                                                #[cfg(not(feature = "panel-web-toolbar"))]
                                                let _ = (kind, data, url, document);
                                            }
                                            BrowserOverlayEvent::WebToolbarDetails { id, raw } => {
                                                #[cfg(feature = "panel-web-toolbar")]
                                                if let Some(map) = raw.as_object().cloned() {
                                                    panel.laravel_toolbar.update(cx, |bar, cx| {
                                                        bar.on_details(&id, map, cx)
                                                    });
                                                }
                                                #[cfg(not(feature = "panel-web-toolbar"))]
                                                let _ = (id, raw);
                                            }
                                            BrowserOverlayEvent::ToolbarResponse(response) => {
                                                #[cfg(feature = "panel-web-toolbar")]
                                                panel.laravel_toolbar.update(cx, |bar, cx| {
                                                    bar.on_response(response, cx)
                                                });
                                                #[cfg(not(feature = "panel-web-toolbar"))]
                                                let _ = response;
                                            }
                                            BrowserOverlayEvent::Committed(document, url) => {
                                                panel.on_document_commit(document, url);
                                            }
                                            BrowserOverlayEvent::LoadStart { url, report } => {
                                                panel.page_document.started(&url);
                                                panel.visits.document_started(&url, report);
                                                panel.on_load_start(cx);
                                            }
                                            BrowserOverlayEvent::LoadFailed(report) => {
                                                panel.load_reported(report);
                                            }
                                            BrowserOverlayEvent::PreviewResult {
                                                request_id,
                                                ok,
                                                value,
                                                error,
                                            } => {
                                                if let Some(tx) =
                                                    panel.pending_preview.remove(&request_id)
                                                {
                                                    let reply = if ok {
                                                        Ok(value)
                                                    } else {
                                                        Err(error.unwrap_or_else(|| {
                                                            "Preview script failed.".to_owned()
                                                        }))
                                                    };
                                                    let _ = tx.send(reply);
                                                }
                                            }
                                            BrowserOverlayEvent::ContextMenu(
                                                ContextMenuEvent::Open(request),
                                            ) => {
                                                // A menu still open is replaced, which cancels it.
                                                panel.context_menu = Some(OpenMenu::new(request));
                                                cx.notify();
                                            }
                                            BrowserOverlayEvent::ContextMenu(
                                                ContextMenuEvent::Dismissed,
                                            ) => {
                                                if panel.context_menu.take().is_some() {
                                                    cx.notify();
                                                }
                                            }
                                            BrowserOverlayEvent::OpenTab(request) => {
                                                cx.emit(BrowserTabEvent::OpenTab(request));
                                            }
                                            BrowserOverlayEvent::LoadEnd {
                                                url,
                                                status,
                                                report,
                                            } => {
                                                panel.load_reported(report);
                                                panel.page_settled(&url, status);
                                                panel.on_load_end(cx);
                                            }
                                            BrowserOverlayEvent::Dialog(dialog) => {
                                                panel.show_page_dialog(dialog, cx);
                                            }
                                            BrowserOverlayEvent::Picker(picker) => {
                                                panel.show_page_picker(picker, cx);
                                            }
                                            BrowserOverlayEvent::DevTools(event) => {
                                                panel.devtools_event(event, cx);
                                            }
                                            BrowserOverlayEvent::Closed(reason) => {
                                                panel.page_closed(reason, cx);
                                            }
                                        });
                                        if alive.is_err() {
                                            break;
                                        }
                                    }
                                }));
                                cx.notify();
                            });
                        }
                    }
                    Err(err) if left.is_some() => {
                        // Closed meanwhile: a tab on screen loads its address, another one when
                        // it shows.
                        log::info!("the tab's page could not be taken over: {err}");
                        if let Some(panel) = entity.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel.phase = RuntimePhase::Running;
                                panel.maybe_create_view_deferred(cx);
                                cx.notify();
                            });
                        }
                    }
                    Err(err) => {
                        if let Some(panel) = entity.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel.phase = RuntimePhase::Failed(err.to_string());
                                cx.notify();
                            });
                        }
                    }
                }
            };
            #[cfg(any(test, feature = "test-support"))]
            if let Some(open) = test_opener {
                if let Some(view) = left.and_then(|left| {
                    crate::handover_observer::take_promoted_view(left.incarnation, left.page)
                }) {
                    finish(Ok(view), cx);
                    return;
                }
                finish(open(&conn_web::BrowserProfile::Shared, &None), cx);
                return;
            }
            let pending = cx.background_executor().spawn(async move {
                if let Some(left) = left {
                    return take_left_page(left, rect, scale);
                }
                let url = request.url.clone();
                let mut blank = request;
                // The first document loads only once the passkey template is registered, so it
                // gets its token too.
                blank.url = "about:blank".to_owned();
                let view = HostRuntime::global().create_view(blank)?;
                view.register_script_template(passkeys::script_template());
                view.load_url(&url);
                Ok(view)
            });
            cx.spawn(async move |cx| {
                let result = pending.await;
                cx.update(|cx| finish(result, cx));
            })
            .detach();
        });
    }

    /// Pulls a new BGRA frame from CEF only when `frame_generation` advances,
    /// keeping the previous frame on screen across navigations so there is no
    /// blank flash or fade. The frame moves out of the view without a copy;
    /// [`Self::latest_frame`] serves captures from the image drawn here.
    fn refresh_frame(&mut self, cx: &mut Context<'_, Self>) {
        let last_gen = self
            .rendered_frame
            .as_ref()
            .map_or(0, |(generation, _)| *generation);
        let snapshot = {
            let guard = self.view.borrow();
            let Some(view) = guard.as_ref() else {
                return;
            };
            view.take_frame_if_newer(last_gen)
        };
        let Some(snapshot) = snapshot else {
            return;
        };
        // GPUI's `RenderImage` stores premultiplied 32-bit BGRA pixels directly
        // inside `image::RgbaImage`, matching CEF's `on_paint` buffer format.
        let Some(buffer) =
            image::RgbaImage::from_raw(snapshot.width, snapshot.height, snapshot.bgra)
        else {
            return;
        };
        let new_image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let previous = self
            .rendered_frame
            .replace((snapshot.generation, new_image));
        if let Some((_, old_image)) = previous {
            cx.defer(move |cx| cx.drop_image(old_image, None));
        }
    }

    #[cfg(all(
        any(test, feature = "test-support"),
        target_os = "macos",
        feature = "panel-web-toolbar"
    ))]
    pub fn set_frame_for_test(&mut self, frame: Arc<RenderImage>, cx: &mut Context<'_, Self>) {
        self.rendered_frame = Some((1, frame));
        cx.notify();
    }

    /// The newest frame for a capture: one CEF painted since the last draw, else the frame drawn.
    #[cfg(feature = "automation")]
    fn latest_frame(&self) -> Option<conn_web::FrameSnapshot> {
        let drawn = self.rendered_frame.as_ref();
        let newer =
            self.view.borrow().as_ref().and_then(|view| {
                view.frame_if_newer(drawn.map_or(0, |(generation, _)| *generation))
            });
        newer.or_else(|| {
            let (generation, image) = drawn?;
            snapshot_of_image(*generation, image)
        })
    }

    /// The page point under `position`. A captured drag or release past the page's top or left
    /// edge keeps its negative offset, so drag controls and selection autoscroll follow it.
    fn local_coords(&self, position: Point<Pixels>) -> Option<(i32, i32)> {
        let bounds = self.last_bounds.get()?;
        let x = (f32::from(position.x) - bounds.x).round() as i32;
        let y = (f32::from(position.y) - bounds.y).round() as i32;
        Some((x, y))
    }

    /// Records a pointer event as the page receives it, view or not.
    fn note_sent(&mut self, _kind: &'static str, _x: i32, _y: i32) {
        #[cfg(any(test, feature = "test-support"))]
        self.sent_pointer.push((_kind, _x, _y));
    }

    /// The pointer events sent to the page, in page coordinates.
    #[cfg(any(test, feature = "test-support"))]
    pub fn sent_pointer_for_test(&self) -> &[(&'static str, i32, i32)] {
        &self.sent_pointer
    }

    /// The keys pressed in the page, view or not.
    #[cfg(any(test, feature = "test-support"))]
    pub fn sent_keys_for_test(&self) -> &[String] {
        &self.sent_keys
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn page_origin_for_test(&self) -> Option<Point<Pixels>> {
        let bounds = self.last_bounds.get()?;
        Some(gpui_kit::point(px(bounds.x), px(bounds.y)))
    }

    /// Shows `error` as the page's load error, as Chromium's would be shown.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_load_error_for_test(
        &mut self,
        error: Option<conn_web::LoadError>,
        cx: &mut Context<'_, Self>,
    ) {
        self.load_error_for_test = error;
        cx.notify();
    }

    /// The addresses the error view's Retry loaded.
    #[cfg(any(test, feature = "test-support"))]
    pub fn retries_for_test(&self) -> &[String] {
        &self.retries_for_test
    }

    /// Why the main frame's last load failed, until the next load starts.
    fn page_load_error(&self) -> Option<conn_web::LoadError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(error) = &self.load_error_for_test {
            return Some(error.clone());
        }
        self.view
            .borrow()
            .as_ref()
            .and_then(BrowserView::load_error)
    }
}

impl crate::web_pointer::WebPointer for BrowserPanel {
    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.user_load = true;
        let first = self.page_use.touch();
        self.use_page(first, cx);
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(button) = map_mouse_button(event.button) else {
            return;
        };
        self.note_sent("down", x, y);
        if let Some(view) = self.view.borrow().as_ref() {
            view.set_focus(true);
            let click_count = i32::try_from(event.click_count).unwrap_or(1).max(1);
            view.send_mouse_down(
                x,
                y,
                button,
                click_count,
                map_modifiers(event.modifiers, Some(event.button), false),
            );
        }
    }

    fn handle_mouse_up(&mut self, event: &MouseUpEvent) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(button) = map_mouse_button(event.button) else {
            return;
        };
        self.note_sent("up", x, y);
        if let Some(view) = self.view.borrow().as_ref() {
            let click_count = i32::try_from(event.click_count).unwrap_or(1).max(1);
            view.send_mouse_up(
                x,
                y,
                button,
                click_count,
                map_modifiers(event.modifiers, None, false),
            );
        }
    }

    fn handle_mouse_move(&mut self, event: &MouseMoveEvent, leave: bool) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        self.note_sent("move", x, y);
        if let Some(view) = self.view.borrow().as_ref() {
            view.send_mouse_move(
                x,
                y,
                map_modifiers(event.modifiers, event.pressed_button, false),
                leave,
            );
        }
    }

    fn handle_scroll(&mut self, event: &ScrollEvent) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(wheel) = wheel_deltas(&mut self.wheel, event, std::time::Instant::now()) else {
            return;
        };
        if let Some(view) = self.view.borrow().as_ref() {
            let modifiers = map_modifiers(event.modifiers, None, false);
            if wheel.precise {
                view.send_precise_mouse_wheel(x, y, wheel.dx, wheel.dy, modifiers);
            } else {
                view.send_mouse_wheel(x, y, wheel.dx, wheel.dy, modifiers);
            }
        }
    }
}

impl BrowserPanel {
    /// Escape cancels the open menu; Up and Down move through it; Enter runs the highlighted row.
    fn handle_context_menu_key(&mut self, key: &str, cx: &mut Context<'_, Self>) {
        match key {
            "escape" => self.context_menu = None,
            "down" | "up" => {
                if let Some(menu) = self.context_menu.as_mut() {
                    menu.step(key == "down");
                }
            }
            "enter" => {
                if let Some(index) = self.context_menu.as_ref().and_then(OpenMenu::cursor) {
                    self.run_context_row(index, cx);
                }
            }
            _ => return,
        }
        cx.notify();
    }

    fn choose_context_row(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run_context_row(index, cx);
    }

    /// Runs the command of row `index` and closes the menu. One that edits the page's text counts as
    /// typing: nothing else tells that a form was filled that way.
    fn run_context_row(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        let Some(menu) = &self.context_menu else {
            return;
        };
        let edits = menu.edits_text(index);
        if !menu.choose(index) {
            return;
        }
        self.context_menu = None;
        if edits {
            let first = self.page_use.type_text();
            self.use_page(first, cx);
        }
        cx.notify();
    }

    fn hover_context_row(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        if let Some(menu) = self.context_menu.as_mut() {
            menu.hover(index);
            cx.notify();
        }
    }

    fn dismiss_context_menu(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.focus_handle.is_focused(window) {
            return;
        }
        if self.context_menu.is_some() {
            // The open menu takes the keyboard; nothing reaches the page.
            self.handle_context_menu_key(event.keystroke.key.as_str(), cx);
            cx.stop_propagation();
            return;
        }
        // The picker under a sign-in field takes the arrow keys and Enter on a highlighted row.
        // Escape closes it and still reaches the page, as in upstream.
        let modifiers = event.keystroke.modifiers;
        if !modifiers.platform
            && !modifiers.control
            && !modifiers.alt
            && !modifiers.shift
            && self.handle_inline_key(event.keystroke.key.as_str(), cx)
        {
            cx.stop_propagation();
            return;
        }
        #[cfg(any(test, feature = "test-support"))]
        self.sent_keys.push(event.keystroke.key.clone());
        let first = if crate::web_keyboard::edits_text(&event.keystroke) {
            self.page_use.type_text()
        } else {
            self.page_use.touch()
        };
        self.use_page(first, cx);
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };

        let ks = &event.keystroke;

        // Toggle Developer Tools (`Alt+Command+I`, as in Conn desktop's View menu).
        if ks.modifiers.platform && ks.modifiers.alt && !ks.modifiers.control && ks.key == "i" {
            if view.has_dev_tools() {
                view.close_dev_tools();
            } else {
                view.show_dev_tools(None);
            }
            cx.stop_propagation();
            return;
        }

        // Dispatch standard macOS Cmd+edit shortcuts directly to the focused frame.
        if let Some(edit_cmd) = crate::web_keyboard::standard_edit_command(ks) {
            crate::web_keyboard::execute_edit_command(view, edit_cmd);
            cx.stop_propagation();
            return;
        }

        crate::web_keyboard::dispatch_key_down(view, ks, event.is_held);
        cx.stop_propagation();
    }

    fn handle_key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.focus_handle.is_focused(window) {
            return;
        }
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };

        crate::web_keyboard::dispatch_key_up(view, &event.keystroke);
        cx.stop_propagation();
    }

    fn render_nav_toolbar_group(&self, cx: &mut Context<'_, Self>) -> gpui_kit::Div {
        let state = |available| {
            if available {
                BarButtonState::Idle
            } else {
                BarButtonState::Disabled
            }
        };
        let back = state(self.can_go_back());
        let forward = state(self.can_go_forward());
        chrome::bar_group(&self.tokens)
            .child(
                chrome::bar_button("browser-nav-back", &self.tokens, back)
                    .test_support()
                    .a11y_button("browser.nav.back", "Back")
                    .on_click(cx.listener(|this, _, _, cx| this.go_back(cx)))
                    .child(chrome::bar_icon(
                        "browser-nav-back",
                        "superhero/arrow-left.svg",
                        &self.tokens,
                        back,
                    )),
            )
            .child(
                chrome::bar_button("browser-nav-forward", &self.tokens, forward)
                    .test_support()
                    .a11y_button("browser.nav.forward", "Forward")
                    .on_click(cx.listener(|this, _, _, cx| this.go_forward(cx)))
                    .child(chrome::bar_icon(
                        "browser-nav-forward",
                        "superhero/arrow-right.svg",
                        &self.tokens,
                        forward,
                    )),
            )
            .child(
                chrome::bar_button("browser-nav-reload", &self.tokens, BarButtonState::Idle)
                    .test_support()
                    .a11y_button("browser.nav.reload", "Reload")
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
                    .child(bar_spinning_icon(
                        "browser-reload-spin",
                        chrome::bar_icon(
                            "browser-nav-reload",
                            "superhero/refresh.svg",
                            &self.tokens,
                            BarButtonState::Idle,
                        ),
                        self.is_loading(),
                    )),
            )
    }

    fn render_vault_logins_popover(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if !self.vault_logins.open {
            return None;
        }
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let bg = to_hsla(self.tokens.popover);
        let border = to_hsla(self.tokens.shell_inner_border);
        let hover = to_hsla(self.tokens.shell_highlight);
        let btn_bg = to_hsla(self.tokens.shell_control_raised);
        let btn_border = to_hsla(self.tokens.shell_control_raised_border);

        let mut list = v_flex()
            .id("browser-vault-popover")
            .test_support()
            .a11y_group("browser.vault.popover", "Vault logins")
            .w(px(280.0))
            .max_h(px(320.0))
            .p(px(8.0))
            .gap(px(6.0))
            .rounded(px(12.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .shadow_lg()
            .floating_surface()
            .dismissed_by_press_on_sheet({
                let panel = cx.entity();
                move |_, cx| {
                    panel.update(cx, |panel, cx| {
                        panel.vault_logins.open = false;
                        cx.notify();
                    });
                }
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px(px(4.0))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(superhero_icon("superhero/key.svg", 13.0, fg))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child("Vault logins"),
                            ),
                    )
                    .child(
                        div()
                            .id("browser-vault-close")
                            .a11y_button("browser.vault.close", "Close Vault logins")
                            .px(px(5.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.vault_logins.open = false;
                                cx.notify();
                            }))
                            .child(superhero_icon("superhero/close.svg", 11.0, muted)),
                    ),
            );

        if let Some(feedback) = &self.vault_logins.feedback {
            list = list.child(
                div()
                    .px(px(6.0))
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(feedback.clone()),
            );
        }

        if self.vault_logins.loading {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(8.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child("Checking Vault…"),
            );
        } else if self.vault_logins.status == Some(VaultLoginsStatus::Locked) {
            list = list.child(
                v_flex()
                    .gap(px(6.0))
                    .px(px(4.0))
                    .py(px(4.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(muted)
                            .child("Vault is locked."),
                    )
                    .child(
                        div()
                            .id("browser-vault-unlock")
                            .a11y_button("browser.vault.unlock", "Unlock Vault")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(btn_bg)
                            .border_1()
                            .border_color(btn_border)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_vault_logins_popover(true, cx);
                            }))
                            .child("Unlock Vault…"),
                    ),
            );
        } else if let Some(err) = &self.vault_logins.error {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(4.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child(err.clone()),
            );
        } else if self.vault_logins.items.is_empty() {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child("No saved Vault logins for this HTTPS origin."),
            );
        } else {
            for item in &self.vault_logins.items {
                let id_u = item.id.clone();
                let id_p = item.id.clone();
                let id_o = item.id.clone();
                let pill =
                    |id: String, label: &'static str, field: VaultLoginField, item_id: String| {
                        div()
                            .id(gpui_kit::SharedString::from(id))
                            .a11y_button(
                                gpui_kit::SharedString::from(format!(
                                    "browser.vault.fill.{}.{}",
                                    item_id,
                                    field.as_str()
                                )),
                                format!("Fill {label}"),
                            )
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(btn_bg)
                            .border_1()
                            .border_color(btn_border)
                            .text_size(px(11.0))
                            .text_color(fg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.fill_vault_login(item_id.clone(), field, cx);
                            }))
                            .child(label)
                    };
                list = list.child(
                    v_flex()
                        .gap(px(4.0))
                        .px(px(6.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(to_hsla(self.tokens.shell_settings_card))
                        .border_1()
                        .border_color(to_hsla(self.tokens.shell_settings_card_border))
                        .child(inline::popover_title(
                            &item.id,
                            self.vault_logins.icons.get(&item.id),
                            item.title.clone(),
                            fg,
                        ))
                        .children(item.username.as_ref().map(|u| {
                            div()
                                .text_size(px(11.0))
                                .text_color(muted)
                                .truncate()
                                .child(u.clone())
                        }))
                        .child(
                            h_flex()
                                .gap(px(4.0))
                                .pt(px(2.0))
                                .child(pill(
                                    format!("vault-fill-user-{}", item.id),
                                    "User",
                                    VaultLoginField::Username,
                                    id_u,
                                ))
                                .child(pill(
                                    format!("vault-fill-pass-{}", item.id),
                                    "Password",
                                    VaultLoginField::Password,
                                    id_p,
                                ))
                                .child(pill(
                                    format!("vault-fill-otp-{}", item.id),
                                    "OTP",
                                    VaultLoginField::Otp,
                                    id_o,
                                )),
                        ),
                );
            }
        }

        // 4px under the bar's containers, or under the edge of a page whose panel draws the bar.
        let top_px = if self.hide_toolbar {
            4.0
        } else {
            chrome::BAR_INSET_PX + chrome::BAR_CONTROL_PX + 4.0
        };
        Some(
            conn_ui::overlay::deferred(
                div().absolute().top(px(top_px)).right(px(72.0)).child(list),
            )
            .with_priority(chrome::PANEL_POPOVER_LAYER_PRIORITY)
            .into_any_element(),
        )
    }

    /// Renders the address-bar trailing Vault controls (passkey waiting status + HTTPS Vault button).
    pub fn render_vault_slot(&self, cx: &mut Context<'_, Self>) -> Option<gpui_kit::AnyElement> {
        let passkey_active = self.passkeys.is_explicit_active();
        let is_https = https_origin(&self.current_url()).is_some();
        if !passkey_active && !is_https {
            return None;
        }
        let muted = to_hsla(self.tokens.muted_foreground);
        let state = if self.vault_logins.open {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        };
        let vault_btn = is_https.then(|| {
            chrome::bar_button("browser-vault-logins-btn", &self.tokens, state)
                .test_support()
                .a11y_button("browser.vault.open", "Vault logins")
                .conn_tooltip("Fill login from Vault", &self.tokens)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_vault_logins_popover(false, cx);
                }))
                .child(chrome::bar_icon(
                    "browser-vault-logins-btn",
                    "superhero/key.svg",
                    &self.tokens,
                    state,
                ))
        });

        Some(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(6.0))
                .children(passkey_active.then(|| {
                    div()
                        .id("browser-passkey-status")
                        .test_support()
                        .a11y_group("browser.passkey-status", "Waiting for Vault")
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child("Waiting for Vault…")
                }))
                .children(vault_btn)
                .into_any_element(),
        )
    }

    fn action_buttons(&self, cx: &mut Context<'_, Self>) -> [impl gpui_kit::Element; 3] {
        let button = |id: &'static str, icon, tooltip: &'static str, state: BarButtonState| {
            chrome::bar_button(id, &self.tokens, state)
                .test_support()
                .a11y_button(id, tooltip)
                .conn_tooltip(tooltip, &self.tokens)
                .when(state == BarButtonState::Disabled, |el| {
                    el.a11y_synthetic_children(|tree| tree.parent_node().set_disabled())
                })
                .child(chrome::bar_icon(id, icon_asset(icon), &self.tokens, state))
        };
        let enabled = |enabled| {
            if enabled {
                BarButtonState::Idle
            } else {
                BarButtonState::Disabled
            }
        };
        let (icon, tooltip) = self.color_scheme.toggle_presentation();
        let scheme = if self.color_scheme == ColorScheme::System {
            BarButtonState::Idle
        } else {
            BarButtonState::On
        };
        let appearance = button("browser.appearance.toggle", icon, tooltip, scheme).on_click(
            cx.listener(|this, _, _, cx| this.set_color_scheme(this.color_scheme.next(), cx)),
        );
        let has_view = self.view.borrow().is_some();
        let devtools = button(
            "browser.nav.devtools",
            IconName::Code,
            "Open DevTools",
            enabled(has_view),
        )
        .when(has_view, |el| {
            el.on_click(cx.listener(|this, _, _, _| this.open_dev_tools()))
        });
        let can_open = opens_in_system_browser(&self.shown_url);
        let external = button(
            "browser.nav.external",
            IconName::ExternalLink,
            "Open in system browser",
            enabled(can_open),
        )
        .when(can_open, |el| {
            el.on_click(cx.listener(|this, _, _, cx| {
                let url = this.current_url();
                if opens_in_system_browser(&url) {
                    cx.open_url(&url);
                }
            }))
        });
        [appearance, devtools, external]
    }

    fn render_actions_toolbar_group(&self, cx: &mut Context<'_, Self>) -> gpui_kit::Div {
        chrome::bar_group(&self.tokens).children(self.action_buttons(cx))
    }

    /// Navigation, the address and the actions. [`Self::toolbar`] draws it.
    fn render_toolbar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let vault_slot = self.render_vault_slot(cx);
        let completions = render_completions(
            &self.completion,
            chrome::BAR_CONTROL_PX,
            &self.tokens,
            Self::choose_completion,
            cx,
        );

        chrome::bar(&self.tokens, chrome::BarEdge::Top)
            .id("browser-toolbar")
            .test_support()
            .a11y(
                gpui_kit::Role::Toolbar,
                "browser.toolbar",
                "Browser toolbar",
            )
            .child(self.render_nav_toolbar_group(cx))
            .child(
                chrome::bar_field(
                    &self.tokens,
                    self.url_input.focus_handle(cx).is_focused(window),
                    "superhero/globe.svg",
                    chrome::bar_input(&self.url_input),
                    vault_slot,
                )
                .id("browser-url-bar")
                .test_support()
                .a11y_group("browser.url-bar", format!("Address bar: {}", self.url))
                .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                    this.step_completion(false, window, cx);
                }))
                .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                    this.step_completion(true, window, cx);
                }))
                .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                    this.dismiss_completion(window, cx);
                }))
                .children(completions),
            )
            .child(self.render_actions_toolbar_group(cx))
            .into_any_element()
    }
}

impl Render for BrowserPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.window_handle = Some(window.window_handle());
        self.open_page_dialogs(window, cx);
        // Keep the address field on the page's URL (navigation, redirects, links).
        let current_url = self
            .view
            .borrow()
            .as_ref()
            .map(BrowserView::url)
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.url.clone());
        if current_url != self.shown_url {
            self.shown_url = current_url.clone();
            if !self.hide_toolbar {
                self.url_input.update(cx, |input, cx| {
                    input.set_value(address_text(&current_url), window, cx);
                });
                self.completion.reset(address_text(&current_url));
            }
            self.report_title(cx);
        }

        let muted = to_hsla(self.tokens.muted_foreground);
        let fg = to_hsla(self.tokens.foreground);
        let tile_bg = to_hsla(self.tokens.shell_tile);
        let tile_border = to_hsla(self.tokens.shell_tile_border);

        let body = {
            self.last_scale.set(window.scale_factor().max(1.0));
            if self.visible.get() {
                self.refresh_frame(cx);
            }

            let has_view = self.view.borrow().is_some();
            let cursor_style = self
                .view
                .borrow()
                .as_ref()
                .map_or(CursorStyle::Arrow, |v| map_cursor_style(v.cursor()));
            let current_image = self.rendered_frame.as_ref().map(|(_, img)| img.clone());

            let status_message = match &self.phase {
                RuntimePhase::Downloading(pct) => Some(format!("Downloading Chromium… {pct}%")),
                RuntimePhase::Starting => Some("Starting Chromium…".to_owned()),
                RuntimePhase::Failed(err) => Some(format!("Chromium failed: {err}")),
                RuntimePhase::Idle if !has_view => {
                    Some("Press Enter in the URL bar to load a page.".to_owned())
                }
                RuntimePhase::Running | RuntimePhase::Idle => None,
            };

            let view_for_prepaint = self.view.clone();
            let hit_tester_for_prepaint = self.hit_tester.clone();
            let annotator_id = self.annotator_id.clone();
            let annotator = self.annotator_state.clone();
            let annotator_withheld = self.annotator_withheld;
            let show_cef_surface = !self.recent_page_visible() && self.page_load_error().is_none();
            let last_bounds = self.last_bounds.clone();
            let last_scale = self.last_scale.clone();
            let should_create = matches!(self.phase, RuntimePhase::Running) && !has_view;
            let entity = cx.entity().downgrade();
            let visible = self.visible.clone();
            let applied_size = self.applied_size.clone();
            let applied_hidden = self.applied_hidden.clone();
            let applied_frame_rate = self.applied_frame_rate.clone();

            let card_clip = self.card_clip.clone();
            let pointer_target = cx.entity().downgrade();
            let page_canvas = canvas(
                move |bounds, window, cx| {
                    let scale = window.scale_factor().max(1.0);
                    last_scale.set(scale);
                    let rect = WebRect {
                        x: f32::from(bounds.origin.x),
                        y: f32::from(bounds.origin.y),
                        width: f32::from(bounds.size.width),
                        height: f32::from(bounds.size.height),
                    };
                    last_bounds.set(Some(rect));
                    let usable = rect.width >= 1.0 && rect.height >= 1.0;

                    if view_for_prepaint.borrow().is_some() {
                        if usable {
                            let size_key = (
                                rect.width.round() as i32,
                                rect.height.round() as i32,
                                scale.to_bits(),
                            );
                            if applied_size.get() != Some(size_key) {
                                applied_size.set(Some(size_key));
                                if let Some(view) = view_for_prepaint.borrow().as_ref() {
                                    view.set_size(rect.width, rect.height, scale);
                                }
                            }
                            let frame_rate = conn_web::frame_rate_for_refresh_interval(
                                window.refresh_interval(cx),
                            );
                            if applied_frame_rate.get() != Some(frame_rate) {
                                applied_frame_rate.set(Some(frame_rate));
                                if let Some(view) = view_for_prepaint.borrow().as_ref() {
                                    view.set_frame_rate(frame_rate);
                                }
                            }
                        }
                        apply_hidden(
                            &view_for_prepaint,
                            &applied_hidden,
                            !(usable && visible.get()),
                        );
                    } else if should_create && let Some(panel) = entity.upgrade() {
                        panel.update(cx, |panel, cx| panel.maybe_create_view_deferred(cx));
                    }

                    if usable && visible.get() && show_cef_surface && !annotator_withheld {
                        if let Some(tester) = hit_tester_for_prepaint.borrow().as_ref() {
                            annotator_surfaces::register(
                                &annotator_id,
                                "Browser",
                                &annotator,
                                tester,
                                window,
                                bounds,
                                cx,
                            );
                        }
                    } else {
                        annotator_surfaces::remove(&annotator_id);
                    }
                    window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal)
                },
                move |bounds, hitbox, window, cx| {
                    let corners = card_clip.frame_corners(bounds);
                    crate::web_pointer::listen(
                        pointer_target,
                        hitbox,
                        corners,
                        cursor_style,
                        window,
                        cx,
                    );
                    if let Some(image) = current_image.as_ref() {
                        let _ =
                            window.paint_image(bounds, bounds, corners, image.clone(), 0, false);
                    }
                },
            )
            .size_full();

            let mut container = div()
                .id("browser-page-viewport")
                .test_support()
                .a11y(
                    gpui_kit::Role::Document,
                    "browser.viewport",
                    format!("Browser page {}", self.url),
                )
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .track_focus(&self.focus_handle)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    this.handle_key_down(event, window, cx);
                }))
                .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
                    this.handle_key_up(event, window, cx);
                }))
                .child(page_canvas)
                .child(self.frames.clone());

            // A page that failed to load: say why, in the page area, with a way to try again.
            if let Some(error) = self.page_load_error() {
                let retry_url = error.url.clone();
                let failure = conn_web::PageFailure::Network(error);
                container = container.child(crate::load_error_view::render_load_error(
                    crate::load_error_view::LoadErrorIds {
                        view: "browser-load-error".into(),
                        view_ax: "browser.load-error".into(),
                        view_label: "Page failed to load".into(),
                        retry: "browser-load-error-retry".into(),
                        retry_ax: "browser.load-error.retry".into(),
                    },
                    crate::load_error_view::LoadErrorText {
                        message: failure.message(),
                        detail: failure.detail(),
                        address: None,
                    },
                    &self.load_error_retry_focus,
                    &self.card_clip,
                    &self.tokens,
                    cx.listener(move |this, _, _, cx| {
                        this.visits.retried(&retry_url, now_ms());
                        this.user_load = true;
                        #[cfg(any(test, feature = "test-support"))]
                        this.retries_for_test.push(retry_url.clone());
                        if let Some(view) = this.view.borrow().as_ref() {
                            view.load_url(&retry_url);
                        }
                        cx.notify();
                    }),
                ));
            }

            if self.recent_page_visible() {
                // The new-tab page replaces the blank page. Its rows open pages even while
                // Chromium starts, so the warm-up or a failed start shows as a line under them.
                let notice = status_message.filter(|_| !matches!(self.phase, RuntimePhase::Idle));
                container = container.child(self.render_recent_page(notice, cx));
            } else if let Some(message) = status_message {
                container = container.child(
                    v_flex()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .size(px(40.0))
                                .rounded(px(10.0))
                                .bg(tile_bg)
                                .border_1()
                                .border_color(tile_border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(superhero_icon("superhero/globe.svg", 18.0, fg)),
                        )
                        .child(
                            div()
                                .text_size(px(UI_TEXT_PX))
                                .line_height(px(UI_LINE_HEIGHT_PX))
                                .text_color(muted)
                                .child(message),
                        ),
                );
            }
            container
        };

        let vault_popover = self.render_vault_logins_popover(cx);
        let inline_picker = self.render_inline_logins_picker(cx);
        #[cfg(feature = "panel-web-toolbar")]
        let laravel_bar = self
            .laravel_toolbar
            .read(cx)
            .is_visible()
            .then(|| WebToolbar::element(&self.laravel_toolbar, cx));
        #[cfg(not(feature = "panel-web-toolbar"))]
        let laravel_bar: Option<gpui_kit::AnyElement> = None;
        let context_menu = self.context_menu.as_ref().and_then(|menu| {
            let bounds = self.last_bounds.get()?;
            let (x, y) = menu.position();
            let origin = gpui_kit::point(px(bounds.x + x as f32), px(bounds.y + y as f32));
            let actions = MenuActions {
                choose: Self::choose_context_row,
                hover: Self::hover_context_row,
                dismiss: Self::dismiss_context_menu,
            };
            Some(render_context_menu(
                menu,
                origin,
                &self.tokens,
                &actions,
                cx,
            ))
        });

        let prompt_dialog = self.render_prompt_dialog(cx);
        if self.hide_toolbar {
            return v_flex()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(body)
                .children(laravel_bar)
                .children(vault_popover)
                .children(inline_picker)
                .children(context_menu)
                .children(prompt_dialog);
        }

        v_flex()
            .relative()
            .size_full()
            .child(ToolbarRegion::element(
                &self.toolbar,
                chrome::BAR_HEIGHT_PX,
                cx,
            ))
            .child(body)
            .children(laravel_bar)
            .children(vault_popover)
            .children(inline_picker)
            .children(context_menu)
            .children(prompt_dialog)
    }
}

/// `icon` of a bar button, turning once a second while `spinning`. GPUI's animation stays still
/// under Reduce Motion.
pub(crate) fn bar_spinning_icon(
    animation: impl Into<gpui_kit::ElementId>,
    icon: gpui_kit::Svg,
    spinning: bool,
) -> gpui_kit::AnyElement {
    if !spinning {
        return icon.into_any_element();
    }
    icon.with_animation(
        animation,
        Animation::new(Duration::from_secs(1)).repeat(),
        |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
    )
    .into_any_element()
}

/// What the host makes for a Browser tab: its page in the shared Browser profile, new windows as
/// tab requests, downloads asked of the user, its own menu, and the overlay bridge's console lines
/// (only those) forwarded.
fn browser_view_request(rect: WebRect, scale: f32, url: &str) -> ViewRequest {
    let mut request = ViewRequest::new(rect, scale, url, &conn_web::BrowserProfile::Shared);
    request.policy.console = vec![conn_web_proto::ConsoleRule {
        levels: Vec::new(),
        origin: None,
        message_contains: Some(OVERLAY_RPC_PREFIX.to_owned()),
        action: conn_web_proto::ConsoleAction::Forward,
    }];
    request
}

/// A page the Conn before this one left in the browser host, for a tab to take over.
#[derive(Clone, Copy, Debug)]
struct LeftPage {
    incarnation: conn_web::ipc::ProcessIncarnation,
    page: conn_web_proto::PageId,
    focused: bool,
}

/// The size of a page that is taken over before it is laid out.
const HIDDEN_PAGE_BOUNDS: WebRect = WebRect {
    x: 0.0,
    y: 0.0,
    width: 900.0,
    height: 700.0,
};

/// The view an update handover promoted for `left`, else one attached to it now.
fn take_left_page(left: LeftPage, bounds: WebRect, scale: f32) -> Result<BrowserView, WebError> {
    let LeftPage {
        incarnation, page, ..
    } = left;
    if let Some(view) = crate::handover_observer::take_promoted_view(incarnation, page) {
        return Ok(view);
    }
    HostRuntime::global()
        .attach_view_for_incarnation(incarnation, page, bounds, scale)
        .map_err(|err| WebError::Runtime(err.to_string()))
}

/// The page bridge, told which document it goes into. A document that has it keeps the first.
fn bridge_script(document: DocumentId) -> String {
    format!(
        "window.__CONN_DOCUMENT__ = {};\n{BROWSER_OVERLAY_BRIDGE_JS}",
        document.0
    )
}

/// The document the page is on. The host reports a document's load and its commit on separate
/// paths, so either can come first.
#[derive(Debug, Default)]
struct PageDocument {
    /// The document committed last, and its address then.
    committed: Option<(DocumentId, String)>,
    /// It committed ahead of its load start.
    ahead: bool,
    /// Where a newer document started that has not committed. What the committed one still says
    /// is late.
    awaited: Option<String>,
    /// The document that started last has ended its load.
    loaded: bool,
}

impl PageDocument {
    fn started(&mut self, url: &str) {
        self.loaded = false;
        let here = std::mem::take(&mut self.ahead)
            && self.committed.as_ref().is_some_and(|(_, at)| at == url);
        self.awaited = (!here).then(|| url.to_owned());
    }

    fn committed(&mut self, document: DocumentId, url: String) {
        self.ahead = self.awaited.take().as_ref() != Some(&url);
        self.committed = Some((document, url));
    }

    /// Whether a report of `document` is about the page shown now.
    #[cfg(feature = "panel-web-toolbar")]
    fn is_current(&self, document: Option<DocumentId>) -> bool {
        self.awaited.is_none() && document == self.committed.as_ref().map(|(id, _)| *id)
    }
}

/// The document an async Vault fill was asked for: the host session, the page and the document,
/// and the origin it was committed at. Page and document ids start again at 1 in a new host
/// session, so the session's generation is part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FillBinding {
    pub(crate) host_generation: u64,
    pub(crate) page: conn_web_proto::PageId,
    pub(crate) document: conn_web_proto::DocumentId,
    pub(crate) expected_origin: String,
}

/// Whether a fill asked for `started` may still go into the page, which now shows `now`. A fill
/// with no binding (the page had no document) never does.
pub(crate) fn fill_binding_holds(started: Option<&FillBinding>, now: Option<&FillBinding>) -> bool {
    started.is_some() && started == now
}

/// One field of a Vault fill, after its lookup.
enum FillStep {
    /// Nothing to do in the host: whether the fill counts as done.
    Done(bool),
    /// Fill through the host, off the UI thread.
    Fill(FillJob),
}

/// A value for the host's atomic fill, bound to the document it was asked for.
struct FillJob {
    control: conn_web::host_runtime::HostPageControl,
    binding: FillBinding,
    field: conn_web_proto::CredentialField,
    secret: conn_web_proto::CredentialSecret,
}

impl FillJob {
    /// Fills the bound document, never another: the host checks the document and origin where
    /// the value goes in. A host that restarted meanwhile refuses it (another generation).
    fn run(self) -> Result<conn_web_proto::FillCredentialOutcome, String> {
        if self.control.host_generation() != self.binding.host_generation
            || self.control.page_id() != self.binding.page
        {
            return Ok(conn_web_proto::FillCredentialOutcome::DocumentChanged);
        }
        let lock = self.field != conn_web_proto::CredentialField::Username;
        self.control.fill_document(
            self.binding.document,
            &self.binding.expected_origin,
            self.field,
            conn_web_proto::CredentialTarget::Auto {
                prefer_focused: true,
            },
            self.secret,
            lock,
        )
    }
}

fn credential_field(field: VaultLoginField) -> conn_web_proto::CredentialField {
    match field {
        VaultLoginField::Username => conn_web_proto::CredentialField::Username,
        VaultLoginField::Password => conn_web_proto::CredentialField::Password,
        VaultLoginField::Otp => conn_web_proto::CredentialField::Otp,
    }
}

/// A `prompt()` the user answers in the panel.
struct PromptDialog {
    page: conn_web_proto::PageId,
    id: conn_web_proto::DialogId,
    origin: String,
    message: String,
    input: Entity<InputState>,
}

fn apply_color_scheme(view: &BrowserView, scheme: conn_panel_proto::ColorScheme) {
    let Some(cdp) = view.cdp() else {
        return;
    };
    let value = match scheme {
        conn_panel_proto::ColorScheme::System => "",
        conn_panel_proto::ColorScheme::Light => "light",
        conn_panel_proto::ColorScheme::Dark => "dark",
    };
    cdp.send(
        "Emulation.setEmulatedMedia",
        serde_json::json!({
            "features": [{
                "name": "prefers-color-scheme",
                "value": value,
            }]
        }),
        Box::new(|_| {}),
    );
}

/// Logs the browser panel's start-up steps: to stderr with `CONN_WEB_TRACE=1`, and in debug
/// builds to `/tmp/conn-web-trace.log`.
fn trace_browser(what: &str) {
    conn_web::trace("conn-browser", what);
}

fn default_browser_url() -> String {
    std::env::var(DEFAULT_URL_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_FALLBACK_URL.to_owned())
}

/// A page that shows nothing: the first load and an empty tab.
fn is_blank_page(url: &str) -> bool {
    url.is_empty() || url == DEFAULT_FALLBACK_URL
}

/// What the address field shows for `url`: a blank page shows the placeholder, not `about:blank`.
fn address_text(url: &str) -> String {
    if url == DEFAULT_FALLBACK_URL {
        String::new()
    } else {
        url.to_owned()
    }
}

fn normalize_url(raw: &str) -> String {
    super::address::resolve_address(raw)
}

/// The page-area status for the runtime's state.
fn runtime_phase(state: &WebRuntimeState) -> RuntimePhase {
    match state {
        WebRuntimeState::Running => RuntimePhase::Running,
        WebRuntimeState::Downloading { progress_percent } => {
            RuntimePhase::Downloading(*progress_percent)
        }
        WebRuntimeState::Failed(why) => RuntimePhase::Failed(why.clone()),
        WebRuntimeState::Starting | WebRuntimeState::NotInstalled => RuntimePhase::Starting,
    }
}

fn initial_phase() -> RuntimePhase {
    match runtime_warmup::state() {
        WebRuntimeState::Running => RuntimePhase::Running,
        WebRuntimeState::Starting => RuntimePhase::Starting,
        WebRuntimeState::Downloading { progress_percent } => {
            RuntimePhase::Downloading(progress_percent)
        }
        WebRuntimeState::Failed(why) => RuntimePhase::Failed(why),
        WebRuntimeState::NotInstalled => RuntimePhase::Idle,
    }
}

/// Sends the hidden state to CEF only when it changes.
fn apply_hidden(
    view: &Rc<RefCell<Option<BrowserView>>>,
    applied: &Rc<Cell<Option<bool>>>,
    hidden: bool,
) {
    if applied.get() == Some(hidden) {
        return;
    }
    if let Some(view) = view.borrow().as_ref() {
        view.set_hidden(hidden);
        applied.set(Some(hidden));
    }
}

fn map_mouse_button(button: MouseButton) -> Option<WebMouseButton> {
    match button {
        MouseButton::Left => Some(WebMouseButton::Left),
        MouseButton::Middle => Some(WebMouseButton::Middle),
        MouseButton::Right => Some(WebMouseButton::Right),
        MouseButton::Navigate(_) => None,
    }
}

fn map_modifiers(
    modifiers: GpuiModifiers,
    pressed_button: Option<MouseButton>,
    is_repeat: bool,
) -> WebModifiers {
    WebModifiers {
        shift: modifiers.shift,
        control: modifiers.control,
        alt: modifiers.alt,
        command: modifiers.platform,
        left_button: pressed_button == Some(MouseButton::Left),
        middle_button: pressed_button == Some(MouseButton::Middle),
        right_button: pressed_button == Some(MouseButton::Right),
        is_repeat,
    }
}

fn map_cursor_style(kind: CursorKind) -> CursorStyle {
    match kind {
        CursorKind::Default | CursorKind::Wait => CursorStyle::Arrow,
        CursorKind::Pointer => CursorStyle::PointingHand,
        CursorKind::Text => CursorStyle::IBeam,
        CursorKind::Crosshair => CursorStyle::Crosshair,
        CursorKind::Move | CursorKind::Grab => CursorStyle::OpenHand,
        CursorKind::Grabbing => CursorStyle::ClosedHand,
        CursorKind::NotAllowed => CursorStyle::OperationNotAllowed,
        CursorKind::ResizeEW => CursorStyle::ResizeLeftRight,
        CursorKind::ResizeNS => CursorStyle::ResizeUpDown,
        CursorKind::ResizeNESW => CursorStyle::ResizeUpLeftDownRight,
        CursorKind::ResizeNWSE => CursorStyle::ResizeUpRightDownLeft,
        CursorKind::ResizeCol => CursorStyle::ResizeColumn,
        CursorKind::ResizeRow => CursorStyle::ResizeRow,
        CursorKind::VerticalText => CursorStyle::IBeamCursorForVerticalLayout,
        CursorKind::ContextMenu => CursorStyle::ContextualMenu,
        CursorKind::Alias => CursorStyle::DragLink,
        CursorKind::Copy => CursorStyle::DragCopy,
    }
}

/// Whether the page-state count `current` differs from `seen`, which then records it.
fn page_state_advanced(current: Option<u64>, seen: &mut Option<u64>) -> bool {
    if current == *seen {
        return false;
    }
    *seen = current;
    true
}

/// Whole-pixel wheel deltas for CEF and whether a trackpad's precise deltas produced them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WheelDeltas {
    dx: i32,
    dy: i32,
    precise: bool,
}

/// Turns a scroll event into whole-pixel deltas, carrying a trackpad's fractions in `wheel`.
/// `None` when nothing whole is left to send.
fn wheel_deltas(
    wheel: &mut conn_web::WheelAccumulator,
    event: &ScrollEvent,
    now: std::time::Instant,
) -> Option<WheelDeltas> {
    let deltas = match event.delta {
        ScrollDelta::Pixels(p) => {
            let phase = match event.touch_phase {
                TouchPhase::Started => conn_web::WheelPhase::Began,
                TouchPhase::Moved => conn_web::WheelPhase::Changed,
                TouchPhase::Ended | TouchPhase::Cancelled => conn_web::WheelPhase::Ended,
            };
            let (dx, dy) = wheel.accumulate(f32::from(p.x), f32::from(p.y), phase, now);
            WheelDeltas {
                dx,
                dy,
                precise: true,
            }
        }
        ScrollDelta::Lines(l) => {
            // A mouse wheel's notches are whole lines; a trackpad fraction must not ride on them.
            wheel.reset();
            WheelDeltas {
                dx: (l.x * SCROLL_LINE_PX).round() as i32,
                dy: (l.y * SCROLL_LINE_PX).round() as i32,
                precise: false,
            }
        }
    };
    (deltas.dx != 0 || deltas.dy != 0).then_some(deltas)
}

/// A capture of a drawn frame: GPUI keeps the pixels CEF painted, in the same BGRA layout.
#[cfg(any(test, feature = "automation"))]
fn snapshot_of_image(generation: u64, image: &RenderImage) -> Option<conn_web::FrameSnapshot> {
    let size = image.size(0);
    let width = u32::try_from(size.width.0).ok()?;
    let height = u32::try_from(size.height.0).ok()?;
    let bgra = image.as_bytes(0)?.to_vec();
    (width > 0 && height > 0 && bgra.len() == width as usize * height as usize * 4).then_some(
        conn_web::FrameSnapshot {
            generation,
            width,
            height,
            bgra,
        },
    )
}

/// A docked toolbar at the top of a panel: navigation, the address, and the actions, with the
/// shared controls' bounds. Both Browser panels draw it.
#[cfg(test)]
pub(crate) fn assert_docked_toolbar(
    window: &Window,
    bar: &'static str,
    navigation: [&'static str; 3],
    field: &'static str,
    actions: [&'static str; 3],
) {
    use gpui_kit::test::TestWindowExt as _;
    let at = |id: &'static str| {
        let bounds = window.find(id).bounds();
        [bounds.left(), bounds.top(), bounds.right(), bounds.bottom()].map(f32::from)
    };
    let [left, top, right, bottom] = at(bar);
    assert_eq!(
        bottom - top,
        37.0,
        "28px controls, 4px around them, and the line"
    );
    // A group's buttons are 2px inside it and apart.
    let group = |start: f32| {
        [0.0, 26.0, 52.0].map(|x| [start + x, top + 6.0, start + x + 24.0, top + 30.0])
    };
    let width = 80.0;
    assert_eq!(navigation.map(at), group(left + 6.0));
    assert_eq!(actions.map(at), group(right - 4.0 - width + 2.0));
    assert_eq!(
        at(field),
        [
            left + 8.0 + width,
            top + 4.0,
            right - 8.0 - width,
            top + 32.0
        ],
        "the address takes what is left"
    );
}

/// The completions hang from `field`, as wide as it is inside its line.
#[cfg(test)]
pub(crate) fn assert_completions_under(window: &Window, field: &'static str) {
    use gpui_kit::test::TestWindowExt as _;
    let field = window.find(field).bounds();
    let list = window.find("browser-completions").bounds();
    assert_eq!(list.left(), field.left() + px(1.0));
    assert_eq!(list.right(), field.right() - px(1.0));
    assert!(list.top() > field.bottom() && list.top() < field.bottom() + px(8.0));
}

#[cfg(test)]
mod surface_tests {
    use super::*;
    use gpui_kit::{Modifiers as GpuiModifiers, point};
    use std::time::Instant;

    /// A form that another Mac moved its tab on from is where its tab is again once that Mac comes
    /// back to it.
    #[gpui_kit::test]
    fn a_form_is_in_place_again_when_its_tab_returns(cx: &mut gpui_kit::TestAppContext) {
        const FORM: &str = "https://example.test/form";
        const NEXT: &str = "https://example.test/next";
        let (_, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = crate::shots::tokens_for("dark-ocean");
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| BrowserPanel::new(tokens, Default::default(), window, cx))
            })
            .expect("a window")
        });
        let saved = cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                panel.address_changed_for_test(FORM, cx);
                panel.type_text_for_test();
                [NEXT, FORM].map(|url| {
                    panel.follow(url, cx);
                    assert_eq!(panel.target_url(), FORM, "the form stays");
                    panel.saved_url()
                })
            })
        });
        assert_eq!(saved, [NEXT, FORM]);
    }

    #[gpui_kit::test]
    fn legacy_toolbar_exposes_only_inline_actions_and_gates_clicks(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{Element as _, accesskit};

        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = crate::shots::tokens_for("dark-ocean");
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| BrowserPanel::new(tokens, Default::default(), window, cx))
            })
            .expect("legacy Browser window")
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_docked_toolbar(
                window,
                "browser-toolbar",
                [
                    "browser-nav-back",
                    "browser-nav-forward",
                    "browser-nav-reload",
                ],
                "browser-url-bar",
                [
                    "browser.appearance.toggle",
                    "browser.nav.devtools",
                    "browser.nav.external",
                ],
            );
            assert_eq!(window.find("browser-nav-back").label(), Some("Back"));
            assert_eq!(window.find("browser-nav-reload").label(), Some("Reload"));
            // The page runs from edge to edge under the bar's line.
            let page = window.find("browser-page-viewport").bounds();
            let bar = window.find("browser-toolbar").bounds();
            assert_eq!((page.left(), page.right()), (bar.left(), bar.right()));
            assert_eq!(page.top(), bar.bottom());
        })
        .expect("the docked toolbar");
        for (url, can_open) in [
            ("about:blank", false),
            ("file:///tmp/report.html", false),
            ("https://example.com/", true),
        ] {
            cx.update_window(window, |_, window, cx| {
                panel.update(cx, |page, cx| {
                    page.commit_url_for_test(url, cx);
                    cx.notify();
                });
                window.render_frame(cx);
                let actions = panel.update(cx, |page, cx| {
                    page.action_buttons(cx).map(|button| {
                        let mut node =
                            accesskit::Node::new(button.a11y_role().expect("button role"));
                        button.write_a11y_info(&mut node);
                        (
                            node.author_id().expect("action id").to_owned(),
                            node.supports_action(accesskit::Action::Click),
                        )
                    })
                });
                assert_eq!(
                    actions,
                    [
                        ("browser.appearance.toggle".into(), true),
                        ("browser.nav.devtools".into(), false),
                        ("browser.nav.external".into(), can_open),
                    ],
                    "only these three controls belong in the actions pill at {url}"
                );
                assert_eq!(
                    window.find("browser.nav.devtools").label(),
                    Some("Open DevTools")
                );
                assert_eq!(
                    window.find("browser.nav.external").label(),
                    Some("Open in system browser")
                );
                assert!(window.try_find("browser-more-menu").is_none());
                assert!(window.try_find("browser-annotations-queue").is_none());
                window.click("browser.nav.external", cx);
            })
            .expect("render and click legacy toolbar");
            assert_eq!(cx.opened_url().as_deref(), can_open.then_some(url));
        }
        cx.update_window(window, |_, w, cx| w.click("browser.appearance.toggle", cx))
            .expect("click appearance");
        assert_eq!(
            cx.read(|cx| panel.read(cx).color_scheme()),
            ColorScheme::Dark
        );

        // The address field takes the keyboard, and its completions hang from it.
        const PAGE: &str = "https://dock.test/page";
        cx.update_window(window, |_, w, cx| {
            panel.update(cx, |page, cx| {
                page.set_history_context(Some("dock".into()), None, cx);
                page.navigate(PAGE, cx);
                page.load_for_test(PAGE, 200);
                page.navigate("about:blank", cx);
            });
            w.activate_window();
            w.render_frame(cx);
        })
        .expect("a visited page");
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| {
            panel.update(cx, |page, cx| page.focus_address(w, cx));
            w.input("dock", cx);
        })
        .expect("typing");
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            assert_completions_under(w, "browser-url-bar");
            w.click("browser-completion-0", cx);
            assert_eq!(panel.read(cx).target_url(), PAGE);
        })
        .expect("completions");
    }

    /// An update hands a tab its page: it loads nothing, says where the page is, keeps the page's
    /// keyboard without telling it, and first sends what was typed before it was there.
    #[gpui_kit::test]
    fn a_tab_takes_over_a_page_without_loading_it(cx: &mut gpui_kit::TestAppContext) {
        use crate::handover_queue::{self, Capture};
        use crate::isolated_surface::TestViewOpener;
        use conn_web::host_runtime::testing::ScriptedHost;
        use conn_web_proto::{ClientToHost, InputEvent, KeyPhase, PageId};
        use std::os::unix::fs::PermissionsExt as _;

        let channel = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("private channel");
        cx.executor().allow_parking();
        let chromium = Rc::new(RefCell::new(ScriptedHost::default()));
        let opener = chromium.clone();
        let (window, panel) = cx.update(|cx| {
            cx.set_global(TestViewOpener(Rc::new(move |_, _| {
                Ok(opener.borrow_mut().open())
            })));
            gpui_kit::init(cx);
            let tokens = crate::shots::tokens_for("dark-ocean");
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| BrowserPanel::new(tokens, Default::default(), window, cx))
            })
            .expect("a window")
        });
        handover_queue::start_capture(Capture {
            dir: channel.path().to_owned(),
            handover_nonce: 1,
            pages: [1].into(),
        });
        handover_queue::deliver_and_hold(channel.path(), [1], |_| true).expect("nothing yet");
        let key = gpui_kit::Keystroke::parse("a").expect("a key");
        assert!(handover_queue::capture_keystroke(PageId(1), &key, false));
        let host = conn_web::ipc::ProcessIncarnation {
            pid: 4242,
            start_time_us: 1_000,
        };
        cx.update(|cx| {
            panel.update(cx, |panel, cx| {
                panel.set_visible(true, cx);
                let saved = Some("https://saved.test/".to_owned());
                panel.take_over(host, PageId(1), saved, true, cx);
            });
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                let page = panel.handover_page().expect("its page").page;
                assert_eq!(page, PageId(1));
                assert_eq!(panel.page_url(), "https://site.test/", "where the page is");
                // Typed into the stand-in after the held keys went.
                let client = panel.handover_page().expect("its page").client;
                let client = client.expect("a real page");
                handover_queue::send_keystroke(&client, &key, false);
                panel.focus_page(window, cx);
            });
        })
        .expect("a window");
        cx.run_until_parked();
        cx.read(|cx| panel.read(cx).ensure_bridge_injected());
        // Two scripts: the bridge as the page was taken over, and the one just now.
        let mut chromium = chromium.borrow_mut();
        let mut sent = chromium.sent_before_next_script();
        sent.extend(chromium.sent_before_next_script());
        let keys = sent.iter().filter_map(|message| match message {
            ClientToHost::Input(input) => Some(&input.event),
            _ => None,
        });
        assert!(
            matches!(
                keys.collect::<Vec<_>>()[..],
                [
                    InputEvent::Key {
                        phase: KeyPhase::Up,
                        ..
                    },
                    InputEvent::Key {
                        phase: KeyPhase::Up,
                        ..
                    }
                ]
            ),
            "the held key and the next one, once, and no focus change: {sent:?}"
        );
        assert!(
            !sent.iter().any(|message| matches!(
                message,
                ClientToHost::Navigate { .. } | ClientToHost::History { .. }
            )),
            "nothing loads: {sent:?}"
        );
        assert!(!handover_queue::capture_keystroke(PageId(1), &key, false));
        handover_queue::release_held();
    }

    /// The page's frames repaint it alone, over and over. What the toolbars show still follows
    /// the page and the keyboard.
    #[cfg(feature = "panel-web-toolbar")]
    #[gpui_kit::test]
    fn page_frames_do_not_build_the_toolbars_again(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::test::TestWindowExt as _;
        const PAGE: &str = "https://frames.test/page";
        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = crate::shots::tokens_for("dark-ocean");
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                window.activate_window();
                cx.new(|cx| BrowserPanel::new(tokens, Default::default(), window, cx))
            })
            .expect("a window")
        });
        cx.update(|cx| {
            panel.update(cx, |page, cx| {
                page.set_history_context(Some("frames".into()), None, cx);
                page.navigate(PAGE, cx);
                page.load_for_test(PAGE, 200);
            });
            panel.read(cx).laravel_toolbar().update(cx, |bar, cx| {
                let data = serde_json::json!({
                    "request_id": "r1", "profiler": {},
                    "request": {"method": "GET", "uri": "/page"},
                });
                let data = serde_json::from_value(data).expect("a payload");
                bar.on_page_data(Some(data), PAGE, cx);
            });
        });
        cx.run_until_parked();
        let renders = |cx: &mut gpui_kit::TestAppContext| {
            cx.read(|cx| {
                let page = panel.read(cx);
                (
                    page.frames.read(cx).renders,
                    page.toolbar.read(cx).renders,
                    page.laravel_toolbar.read(cx).renders_for_test,
                )
            })
        };
        let mut seen = None;
        let mut frames = |cx: &mut gpui_kit::TestAppContext| {
            // The draw of a new address sets the field's text, which the next draw takes up once.
            cx.update(|cx| panel.update(cx, |page, cx| page.page_woke(&mut seen, cx)));
            cx.run_until_parked();
            let (page, top, bottom) = renders(cx);
            for _ in 0..5 {
                cx.update(|cx| panel.update(cx, |page, cx| page.page_woke(&mut seen, cx)));
                cx.run_until_parked();
            }
            assert_eq!(renders(cx), (page + 5, top, bottom), "frames only");
            top
        };
        let top = frames(cx);

        // A navigation, then typing with its completions, and frames again after each.
        cx.update(|cx| {
            panel.update(cx, |page, cx| page.navigate("https://frames.test/next", cx));
        });
        cx.run_until_parked();
        assert!(renders(cx).1 > top, "the new address");
        cx.update_window(window, |_, w, _| {
            assert_eq!(
                w.find("browser-url-bar").label(),
                Some("Address bar: https://frames.test/next")
            );
        })
        .expect("window");
        let top = frames(cx);
        cx.update_window(window, |_, w, cx| {
            panel.update(cx, |page, cx| page.focus_address(w, cx));
            w.input("frames", cx);
        })
        .expect("typing");
        cx.run_until_parked();
        assert!(renders(cx).1 > top, "the typed text");
        let id = window.window_id();
        let _ = conn_ui::overlay::take_frame(id);
        frames(cx);
        assert_eq!(
            conn_ui::overlay::take_frame(id).len(),
            6,
            "each reused frame still counts the open list"
        );
        cx.update_window(window, |_, w, cx| {
            assert_completions_under(w, "browser-url-bar");
            w.render_frame(cx);
        })
        .expect("window");
    }

    /// With a panel pinned under it, a page that moves to one without data has its whole area
    /// back, and a press where the panel and the bar were reaches that point of the page.
    #[cfg(feature = "panel-web-toolbar")]
    #[gpui_kit::test]
    fn a_page_without_data_takes_back_the_area_of_a_pinned_dock(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = crate::shots::tokens_for("dark-ocean");
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| BrowserPanel::new(tokens, Default::default(), window, cx))
            })
            .expect("a window")
        });
        let press = |cx: &mut gpui_kit::TestAppContext, at: Point<Pixels>| {
            cx.update_window(window, |_, w, cx| {
                w.pointer_move(at, None, cx);
                w.pointer_down(at, MouseButton::Left, cx);
                w.pointer_up(at, MouseButton::Left, cx);
                w.render_frame(cx);
                panel
                    .read(cx)
                    .sent_pointer_for_test()
                    .iter()
                    .filter(|(kind, ..)| *kind == "down")
                    .map(|(_, x, y)| (*x, *y))
                    .collect::<Vec<_>>()
            })
            .expect("window")
        };
        let page = |cx: &mut gpui_kit::TestAppContext| {
            cx.update_window(window, |_, w, cx| {
                w.render_frame(cx);
                w.find("browser-page-viewport").bounds()
            })
            .expect("window")
        };
        cx.update(|cx| {
            panel.update(cx, |page, cx| page.navigate("https://dock.test/data", cx));
        });
        let full = page(cx);
        cx.update(|cx| {
            panel.read(cx).laravel_toolbar().update(cx, |bar, cx| {
                let data = serde_json::json!({
                    "request_id": "r1", "profiler": {},
                    "request": {"method": "GET", "uri": "/data"},
                });
                let data = serde_json::from_value(data).expect("a payload");
                bar.on_page_data(Some(data), "https://dock.test/data", cx);
            });
        });
        let docked = page(cx);
        assert_eq!(full.bottom() - docked.bottom(), px(chrome::BAR_HEIGHT_PX));
        assert_eq!(full.origin, docked.origin, "the page's own origin stays");
        cx.update_window(window, |_, w, cx| {
            w.click("laravel-toolbar-item-timings", cx);
            let sheet = w.find("laravel-toolbar-sheet").bounds();
            assert_eq!(sheet.bottom(), docked.bottom());
            assert_eq!(sheet.left(), docked.left() + px(4.0));
            assert_eq!(sheet.right(), docked.right() - px(4.0));
        })
        .expect("a pinned panel");
        let under_sheet = gpui_kit::point(px(40.0), docked.bottom() - px(20.0));
        let on_bar = gpui_kit::point(px(40.0), docked.bottom() + px(18.0));
        assert_eq!(press(cx, under_sheet), [], "the panel takes its own input");

        cx.update(|cx| panel.update(cx, |page, cx| page.load_start_for_test(cx)));
        assert_eq!(page(cx), full, "no strip is left");
        let rect = cx
            .read(|cx| panel.read(cx).last_bounds.get())
            .expect("page bounds");
        assert_eq!(
            (rect.y, rect.height),
            (f32::from(full.top()), f32::from(full.size.height)),
            "the view gets the same area"
        );
        press(cx, under_sheet);
        let expected = [under_sheet, on_bar].map(|at| {
            let at = at - full.origin;
            (f32::from(at.x) as i32, f32::from(at.y) as i32)
        });
        assert_eq!(press(cx, on_bar), expected);
    }

    fn pixels(dy: f32, phase: TouchPhase) -> ScrollEvent {
        ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.0), px(dy))),
            touch_phase: phase,
            modifiers: GpuiModifiers::default(),
            ..ScrollEvent::default()
        }
    }

    #[test]
    fn trackpad_fractions_reach_the_page() {
        let mut wheel = conn_web::WheelAccumulator::default();
        let start = Instant::now();
        let mut sent = Vec::new();
        for i in 0..8 {
            let at = start + Duration::from_millis(8 * i);
            if let Some(d) = wheel_deltas(&mut wheel, &pixels(0.25, TouchPhase::Moved), at) {
                sent.push(d);
            }
        }
        // Rounding each 0.25 px event sent nothing; together they move the page 2 px.
        assert_eq!(
            sent,
            vec![
                WheelDeltas {
                    dx: 0,
                    dy: 1,
                    precise: true,
                };
                2
            ]
        );
    }

    #[test]
    fn a_gesture_end_drops_the_fraction() {
        let mut wheel = conn_web::WheelAccumulator::default();
        let start = Instant::now();
        let first = wheel_deltas(&mut wheel, &pixels(0.75, TouchPhase::Started), start);
        assert_eq!(first, None);
        let ended = wheel_deltas(
            &mut wheel,
            &pixels(0.0, TouchPhase::Ended),
            start + Duration::from_millis(8),
        );
        assert_eq!(ended, None);
        let next = wheel_deltas(
            &mut wheel,
            &pixels(0.5, TouchPhase::Moved),
            start + Duration::from_millis(16),
        );
        assert_eq!(
            next, None,
            "0.75 px from the ended gesture must not carry over"
        );
    }

    #[test]
    fn mouse_wheel_lines_are_whole_and_not_precise() {
        let mut wheel = conn_web::WheelAccumulator::default();
        let event = ScrollEvent {
            delta: ScrollDelta::Lines(point(0.0, -1.0)),
            ..ScrollEvent::default()
        };
        assert_eq!(
            wheel_deltas(&mut wheel, &event, Instant::now()),
            Some(WheelDeltas {
                dx: 0,
                dy: -SCROLL_LINE_PX as i32,
                precise: false,
            })
        );
    }

    #[test]
    fn only_a_page_state_change_reports_the_title() {
        let mut seen = None;
        assert!(
            !page_state_advanced(None, &mut seen),
            "no view, nothing to report"
        );
        assert!(
            page_state_advanced(Some(0), &mut seen),
            "a new view reports once"
        );
        // Frames wake the panel without changing the count: no title, address or history work.
        for _ in 0..100 {
            assert!(!page_state_advanced(Some(0), &mut seen));
        }
        assert!(
            page_state_advanced(Some(1), &mut seen),
            "a title change reports"
        );
        assert!(!page_state_advanced(Some(1), &mut seen));
    }

    #[test]
    fn a_drawn_frame_still_serves_captures() {
        let (width, height) = (3_u32, 2_u32);
        let bgra: Vec<u8> = (0..width * height * 4).map(|b| b as u8).collect();
        let buffer = image::RgbaImage::from_raw(width, height, bgra.clone()).expect("buffer");
        let image = RenderImage::new(vec![image::Frame::new(buffer)]);
        let snapshot = snapshot_of_image(7, &image).expect("snapshot");
        assert_eq!(snapshot.generation, 7);
        assert_eq!((snapshot.width, snapshot.height), (width, height));
        assert_eq!(
            snapshot.bgra, bgra,
            "the capture is the drawn BGRA, byte for byte"
        );
    }

    #[test]
    fn overlay_bridge_message_deserializes_legacy_and_web_toolbar_wire_tags() {
        for tag in ["laravelToolbar", "webToolbar"] {
            let raw = serde_json::json!({
                "type": tag,
                "kind": "page",
                "data": { "requestId": "req-1" },
                "url": "https://app.test/",
                "document": 7
            })
            .to_string();
            let parsed: OverlayBridgeMessage =
                serde_json::from_str(&raw).expect("toolbar bridge message must deserialize");
            match parsed {
                OverlayBridgeMessage::WebToolbar {
                    kind,
                    data,
                    url,
                    document,
                } => {
                    assert_eq!(document, Some(DocumentId(7)));
                    assert_eq!(kind, "page");
                    assert_eq!(data["requestId"], "req-1");
                    assert_eq!(url, "https://app.test/");
                }
                _ => panic!("expected WebToolbar variant for tag {tag}"),
            }
        }

        for tag in ["laravelToolbarDetails", "webToolbarDetails"] {
            let raw = serde_json::json!({
                "type": tag,
                "id": "req-42",
                "raw": { "queries": [] }
            })
            .to_string();
            let parsed: OverlayBridgeMessage =
                serde_json::from_str(&raw).expect("toolbar details message must deserialize");
            match parsed {
                OverlayBridgeMessage::WebToolbarDetails { id, raw } => {
                    assert_eq!(id, "req-42");
                    assert!(raw["queries"].is_array());
                }
                _ => panic!("expected WebToolbarDetails variant for tag {tag}"),
            }
        }
    }
    #[test]
    fn browser_overlay_bundle_and_rpc_hooks_are_removed() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for removed in [
            "assets/annotation-overlay/inject.js",
            "assets/annotation-overlay/PROVENANCE.md",
            "src/web-anchors.json",
        ] {
            assert!(
                !manifest_dir.join(removed).exists(),
                "deleted overlay asset must stay absent: {removed}"
            );
        }
        for forbidden in [
            "__CONN_ANNOTATIONS__",
            "__ANNOTATOR_HOST__",
            "__CONN_CAPTURE_HOOK__",
            "__connAnnotationsChanged",
            "__CONN_OVERLAY_REPLY__",
            "ConnAnnotationOverlay",
            "conn-annotation-host",
            "attachModeSync",
            // Credentials go in through the host, never a page script.
            "fillCredential",
        ] {
            assert!(
                !BROWSER_OVERLAY_BRIDGE_JS.contains(forbidden),
                "page bridge must not expose removed annotation overlay hook `{forbidden}`"
            );
        }
        for retained in [
            "__LARAVEL_TOOLBAR_HOST__",
            "dismissCredentialInline",
            "previewEval",
            "previewCall",
        ] {
            assert!(
                BROWSER_OVERLAY_BRIDGE_JS.contains(retained),
                "page bridge must keep `{retained}`"
            );
        }
        for removed_msg in [
            serde_json::json!({ "type": "rpc", "requestId": "1", "op": "list" }),
            serde_json::json!({ "type": "mode", "active": true }),
        ] {
            assert!(
                serde_json::from_value::<OverlayBridgeMessage>(removed_msg.clone()).is_err(),
                "removed overlay message must not deserialize: {removed_msg}"
            );
        }
    }
}

#[cfg(test)]
mod host_tests {
    use super::*;

    /// An async Vault value goes only into the document it was asked for, in the host session it
    /// was asked in: after a host restart, page and document ids start again at 1, so ids alone
    /// would match the new host's page.
    #[test]
    fn a_vault_fill_is_refused_after_a_host_restart_even_when_ids_coincide() {
        let asked = FillBinding {
            host_generation: 1,
            page: conn_web_proto::PageId(1),
            document: conn_web_proto::DocumentId(1),
            expected_origin: "https://bank.test".into(),
        };
        assert!(fill_binding_holds(Some(&asked), Some(&asked)));
        let restarted = FillBinding {
            host_generation: 2,
            ..asked.clone()
        };
        assert!(
            !fill_binding_holds(Some(&asked), Some(&restarted)),
            "the same page and document ids in a new host session"
        );
        let navigated = FillBinding {
            document: conn_web_proto::DocumentId(2),
            ..asked.clone()
        };
        assert!(!fill_binding_holds(Some(&asked), Some(&navigated)));
        let other_origin = FillBinding {
            expected_origin: "https://evil.test".into(),
            ..asked
        };
        assert!(!fill_binding_holds(Some(&asked), Some(&other_origin)));
        assert!(!fill_binding_holds(Some(&asked), None), "the page went");
        assert!(!fill_binding_holds(None, None), "no document was asked for");
    }

    #[test]
    fn a_browser_tab_forwards_only_its_bridge_console_lines() {
        let request = browser_view_request(
            WebRect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            2.0,
            "https://a.test/",
        );
        assert_eq!(request.profile, conn_web_proto::ProfileSelector::Shared);
        assert_eq!(request.policy.console.len(), 1);
        assert_eq!(
            request.policy.console[0].message_contains.as_deref(),
            Some(OVERLAY_RPC_PREFIX)
        );
        assert_eq!(
            request.policy.downloads,
            conn_web_proto::DownloadPolicy::AskController,
            "downloads ask Conn's save panel"
        );
        assert!(request.policy.network.is_none(), "an ordinary tab");
    }
}
