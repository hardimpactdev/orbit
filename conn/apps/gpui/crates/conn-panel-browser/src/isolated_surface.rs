//! The isolated CEF surface behind every embedded document and video.
//!
//! It reuses the app's CEF runtime and offscreen frame/input path, and deliberately nothing else
//! of the browser panel: no overlay, annotation, vault, Laravel toolbar, DevTools or context menu,
//! and no way to navigate away from the host page it was made with.
//!
//! The host page is served from a bounded loopback server ([`LocalPage`]), not a `data:` URL:
//! Chromium treats a page with no network address as public and, with its local-network
//! protections on, blocks it from loading a loopback or LAN `conn-server`. A loopback page may
//! load any address, so the protections stay on and the guest keeps its sandbox and CSP.
//!
//! The only channel from the page to the app is the console, and only lines that start with a
//! per-surface random prefix reach the owner. A guest inside the host page cannot read the prefix
//! (the host page's script holds it, and a sandboxed guest cannot reach the host page), so it
//! cannot forge those lines. The owner treats every line as untrusted data. The prefix never
//! leaves this process and the surface logs nothing about page contents or URLs.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use conn_theme::Tokens;
use conn_web::host_runtime::{HostRuntime, HostView, ReattachError, ViewRequest};
use conn_web::{
    BrowserProfile, HiddenMode, LoadOutcome, LoadReport, LoadSignal, PageFailure, PageLoadState,
    Rect as WebRect, RequestPolicy, WebError, WebRuntimeState,
};
use conn_web_proto::{
    CloseReason, ConsoleAction, ConsoleRule, ScriptRunAt, ScriptWorld, UserScript,
};
use gpui_kit::prelude::*;
use gpui_kit::{
    Context, Corners, CursorStyle, EventEmitter, FocusHandle, IntoElement, KeyDownEvent,
    KeyUpEvent, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render,
    RenderImage, ScrollDelta, ScrollEvent, SharedString, Styled, Task, TouchPhase, Window, canvas,
    div, px,
};
use serde_json::Value;

use crate::annotator_surfaces::{self, SurfaceHitTester};
use crate::handover_observer::HandoverPage;
use crate::input::{map_cursor_style, map_modifiers, map_mouse_button};
use crate::local_page::{LocalPage, random_hex};
use crate::runtime_warmup;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::theme::hsla;

/// Maximum serialized guest-message byte length accepted across the isolated surface bridge.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;

const SCROLL_LINE_PX: f32 = 40.0;
const UI_TEXT_PX: f32 = 13.0;
const UI_LINE_HEIGHT_PX: f32 = 20.0;
/// The most events waiting for the main thread; a flooding page loses the rest.
const EVENT_QUEUE: usize = 256;
/// A console line this long can only be abuse (the host page caps messages below it).
const MAX_CONSOLE_BYTES: usize = MAX_MESSAGE_BYTES + 1024;

/// Where the shared Chromium runtime is, as far as this surface can tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SurfacePhase {
    Idle,
    Downloading(u8),
    Starting,
    Running,
    Failed(String),
    /// The loopback server for the host page could not start.
    PageUnavailable,
    /// The page's own browser profile (a web panel's) could not be opened. No view is made in
    /// any other profile instead.
    ProfileUnavailable(String),
}

/// A view's network policy, as the surface hands it to Chromium.
pub type SurfaceRequestPolicy = Option<Arc<dyn RequestPolicy>>;

/// Stands in for Chromium in tests: a surface counts the runtime as running and asks this for
/// each view instead of asking the CEF host for one. Tests see which profile a view was
/// asked in, and the network policy it was asked with.
#[cfg(any(test, feature = "test-support"))]
#[expect(
    clippy::type_complexity,
    reason = "a test stand-in for one call; naming the closure type adds nothing"
)]
pub struct TestViewOpener(
    pub Rc<dyn Fn(&BrowserProfile, &SurfaceRequestPolicy) -> Result<HostView, WebError>>,
);

#[cfg(any(test, feature = "test-support"))]
impl gpui_kit::Global for TestViewOpener {}

#[cfg(any(test, feature = "test-support"))]
impl fmt::Debug for TestViewOpener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestViewOpener(..)")
    }
}

type RecordedPage = (conn_web::ipc::ProcessIncarnation, conn_web_proto::PageId);

/// Simulates an attach reply and successful fresh loads without running Chromium.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct TestPageHost(pub fn(RecordedPage) -> Result<PageRecord, ReattachError>);

#[cfg(test)]
impl gpui_kit::Global for TestPageHost {}

enum ViewOpen {
    Created(Result<HostView, WebError>),
    Reattached(Result<HostView, ReattachError>),
    #[cfg(test)]
    TestEvent(SurfaceEvent),
}

/// Whether Chromium can make views now (a test's stand-in counts).
pub(crate) fn runtime_running(cx: &gpui_kit::App) -> bool {
    #[cfg(test)]
    if cx.has_global::<TestPageHost>() {
        return true;
    }
    #[cfg(any(test, feature = "test-support"))]
    if cx.has_global::<TestViewOpener>() {
        return true;
    }
    let _ = cx;
    runtime_warmup::state() == WebRuntimeState::Running
}

/// What the host enforces for a surface's page: the owner's network isolation, new windows as
/// tab requests only for a page held to one origin, no downloads or menu, the console lines that
/// carry the surface's prefix, and the owner's document-start script.
fn surface_policy(
    request_policy: &SurfaceRequestPolicy,
    prefix: &str,
    popups: bool,
    script: Option<UserScript>,
) -> conn_web_proto::PagePolicy {
    conn_web_proto::PagePolicy {
        network: request_policy
            .as_ref()
            .and_then(|policy| policy.host_network_policy()),
        popups: if popups {
            conn_web_proto::PopupPolicy::RequestTab
        } else {
            conn_web_proto::PopupPolicy::Deny
        },
        downloads: conn_web_proto::DownloadPolicy::Deny,
        permissions: conn_web_proto::PermissionPolicy::default(),
        scripts: script.into_iter().collect(),
        console: (!prefix.is_empty())
            .then(|| ConsoleRule {
                levels: Vec::new(),
                origin: None,
                message_contains: Some(prefix.to_owned()),
                action: ConsoleAction::Forward,
            })
            .into_iter()
            .collect(),
        context_menu: false,
    }
}

/// The document `url` is in and the part (`#...`) of it that it names, if any. Parsed as Chromium
/// does, so one document is the same however its address is written: `https://a.test#/tasks` is in
/// `https://a.test/`. `None` for what is no URL, which is no document's.
fn document_and_part(url: &str) -> Option<(url::Url, Option<String>)> {
    let mut document = url::Url::parse(url).ok()?;
    let part = document.fragment().map(str::to_owned);
    document.set_fragment(None);
    Some((document, part))
}

/// Whether `url` names a part of the document at `shown`, so going there loads no document.
fn is_part_of(url: &str, shown: &str) -> bool {
    document_and_part(url).is_some_and(|(document, part)| {
        part.is_some() && document_and_part(shown).is_some_and(|(shown, _)| shown == document)
    })
}

/// A signed URL: a secret, so it never prints.
pub struct SecretUrl(pub String);

impl fmt::Debug for SecretUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretUrl(..)")
    }
}

/// What the page tells the owner.
#[derive(Debug)]
pub enum SurfaceEvent {
    /// The host page finished loading; its script is ready for [`IsolatedSurface::run_js`].
    /// `url` is the main frame's final URL, after redirects. A surface that reports load
    /// failures ([`IsolatedSurface::report_load_failures`]) sends it only for a page that loaded.
    PageLoaded { url: String },
    /// The main frame's page did not load: a net error, before or after it committed, or an
    /// HTTP 4xx or 5xx answer. Sent only by surfaces that report load failures. The page is not
    /// loaded until a later [`SurfaceEvent::PageLoaded`].
    LoadFailed(PageFailure),
    /// The main frame's address changed, a same-document `pushState` included. Sent only by
    /// surfaces held to one origin (web panels).
    AddressChanged { url: String },
    /// One JSON line the host page wrote with the surface prefix. Untrusted.
    Message(Value),
    /// The reader pressed a mouse button or key in the surface. Owners use it to allow
    /// actions that need a recent user gesture, such as opening a link.
    UserInput {
        /// The key may have changed text in the page.
        typed: bool,
    },
    /// A surface held to one origin asked to show a link in a browser tab: a user's click off
    /// that origin, or a new-tab link.
    OpenTab(conn_web::NewTabRequest),
    /// The surface took over the page an earlier Conn left in the CEF host
    /// ([`IsolatedSurface::reattach_page`]); nothing was loaded, and no `PageLoaded` follows.
    Reattached(PageRecord),
    /// The page could not be taken over. A new page will load when needed.
    ReattachFailed,
}

/// Where a surface's page lives in the CEF host, and what it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageRecord {
    /// The page.
    pub page: conn_web_proto::PageId,
    /// Its committed document.
    pub document: Option<conn_web_proto::DocumentId>,
    /// Its navigation sequence.
    pub nav_seq: u64,
    /// The address it shows now, a same-document `#/...` route included; empty when the host
    /// sent none.
    pub url: String,
    /// The host process it lives in.
    pub incarnation: Option<conn_web::ipc::ProcessIncarnation>,
}

/// What the view's callbacks send the main thread, in the order they fired.
enum Incoming {
    Event(SurfaceEvent),
    /// A stamped main-frame load callback, for a surface that reports load failures.
    Load(LoadReport),
    /// The page closed under the surface.
    Closed(CloseReason),
}

#[derive(Clone)]
struct PanelSurface {
    id: String,
    label: String,
    state: annotator_surfaces::SurfaceState,
}

pub struct IsolatedSurface {
    tokens: Tokens,
    ax_id: SharedString,
    ax_label: SharedString,
    panel_clip: Option<conn_ui::chrome::CardClip>,
    /// The page's own corners, without such a clip.
    corner_radius_px: f32,
    prefix: Rc<RefCell<String>>,
    /// The loopback URL of the host page. Its path is a random token, so it stays out of logs;
    /// the page holds no signed URL.
    page_url: String,
    /// Serves the host page; dropping it stops the server.
    page_server: Option<LocalPage>,
    focus_handle: FocusHandle,
    #[cfg(any(test, feature = "test-support"))]
    last_release: Option<Point<Pixels>>,
    #[cfg(any(test, feature = "test-support"))]
    last_move: Option<(Point<Pixels>, bool)>,
    #[cfg(any(test, feature = "test-support"))]
    sent_pointer: Vec<(&'static str, i32, i32)>,
    view: Rc<RefCell<Option<HostView>>>,
    /// The page of an earlier Conn to take over instead of making one, once.
    reattach: Rc<Cell<Option<RecordedPage>>>,
    /// The page this surface stands in for in a test, which has no view.
    #[cfg(any(test, feature = "test-support"))]
    page_for_test: Option<conn_web_proto::PageId>,
    annotator_surface: Option<PanelSurface>,
    /// Cached CDP hit-tester for the live `HostView`.
    hit_tester: Rc<RefCell<Option<Arc<dyn SurfaceHitTester>>>>,
    rendered_frame: Option<(u64, Arc<RenderImage>)>,
    /// Sub-pixel trackpad scroll carried between wheel events.
    wheel: conn_web::WheelAccumulator,
    pinch_wheel: Option<conn_web::WheelAccumulator>,
    last_bounds: Rc<Cell<Option<WebRect>>>,
    last_scale: Rc<Cell<f32>>,
    applied_size: Rc<Cell<Option<(i32, i32, u32)>>>,
    applied_hidden: Rc<Cell<Option<bool>>>,
    creating_view: Rc<Cell<bool>>,
    visible: Rc<Cell<bool>>,
    /// Make the page even while hidden, so an agent can drive it.
    view_while_hidden: Rc<Cell<bool>>,
    /// What hiding does to the page: an open web panel keeps running, other pages suspend.
    hidden_mode: Rc<Cell<HiddenMode>>,
    /// The only origin the page's main frame may load (a web panel's); `None` leaves it open.
    navigation_origin: Rc<RefCell<Option<String>>>,
    /// The network policy the view is made with: a web panel's, `None` for every other page.
    request_policy: Rc<RefCell<SurfaceRequestPolicy>>,
    /// Optional document-start script (web panels' WebMCP bootstrap), run by the host before the
    /// page's own scripts in documents of its origin.
    document_start_script: Rc<RefCell<Option<UserScript>>>,
    /// The browser profile the page runs in: a web panel's own, or the shared one.
    profile: BrowserProfile,
    /// Whether the main frame's failures are reported ([`SurfaceEvent::LoadFailed`]) instead of
    /// every load end counting as loaded.
    report_load_failures: Rc<Cell<bool>>,
    /// Whether the page loaded, from Chromium's load callbacks; only with `report_load_failures`.
    load_state: PageLoadState,
    phase: SurfacePhase,
    polling_runtime: bool,
    wake_task: Option<Task<()>>,
    event_task: Option<Task<()>>,
}

impl fmt::Debug for IsolatedSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IsolatedSurface")
            .field("ax_id", &self.ax_id)
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

impl Drop for IsolatedSurface {
    fn drop(&mut self) {
        self.hit_tester.borrow_mut().take();
        if let Some(surface) = &self.annotator_surface {
            annotator_surfaces::remove(&surface.id);
        }
    }
}

impl EventEmitter<SurfaceEvent> for IsolatedSurface {}

fn runtime_phase(state: &WebRuntimeState) -> SurfacePhase {
    match state {
        WebRuntimeState::Running => SurfacePhase::Running,
        WebRuntimeState::Downloading { progress_percent } => {
            SurfacePhase::Downloading(*progress_percent)
        }
        WebRuntimeState::Failed(why) => SurfacePhase::Failed(why.clone()),
        WebRuntimeState::Starting | WebRuntimeState::NotInstalled => SurfacePhase::Starting,
    }
}

/// The phase while a start this surface waits for has not settled. The runtime still tells of
/// its last failure until that start gets going, which is no failure of this one.
fn pending_phase(state: &WebRuntimeState) -> SurfacePhase {
    match state {
        WebRuntimeState::Failed(_) => SurfacePhase::Starting,
        state => runtime_phase(state),
    }
}

fn initial_phase() -> SurfacePhase {
    match runtime_warmup::state() {
        WebRuntimeState::Running => SurfacePhase::Running,
        WebRuntimeState::Starting => SurfacePhase::Starting,
        WebRuntimeState::Downloading { progress_percent } => {
            SurfacePhase::Downloading(progress_percent)
        }
        WebRuntimeState::Failed(why) => SurfacePhase::Failed(why),
        WebRuntimeState::NotInstalled => SurfacePhase::Idle,
    }
}

/// Sends the hidden state to CEF only when it changes.
fn apply_hidden(
    view: &Rc<RefCell<Option<HostView>>>,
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

impl IsolatedSurface {
    /// Deliver macOS magnification to a canvas page as precise Ctrl-wheel input.
    pub fn with_pinch_zoom(mut self) -> Self {
        self.pinch_wheel = Some(conn_web::WheelAccumulator::default());
        self
    }

    /// Clips the frames and the pointer to the shell card the surface stands in, in place of
    /// corners of its own: for a page that fills a panel.
    pub fn with_card_clip(mut self, clip: conn_ui::chrome::CardClip) -> Self {
        self.panel_clip = Some(clip);
        self
    }

    /// Corners of its own other than those of a timeline card's body.
    pub fn with_corner_radius(mut self, radius_px: f32) -> Self {
        self.corner_radius_px = radius_px;
        self
    }

    /// `page` builds the host page's HTML from the surface prefix, which the page's script must
    /// put in front of every line it writes to the console for the owner.
    pub fn new(
        page: impl FnOnce(&str) -> String,
        ax_id: impl Into<SharedString>,
        ax_label: impl Into<SharedString>,
        tokens: Tokens,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        // The console prefix and the page's path are capabilities from the OS random source. If
        // it fails the surface stays unavailable; nothing weaker takes its place.
        let served = random_hex().and_then(|secret| {
            let prefix = format!("__CONN_DOC_{secret}__:");
            LocalPage::serve(page(&prefix)).map(|server| (prefix, server))
        });
        let (prefix, page_server, page_url, phase) = match served {
            Ok((prefix, server)) => {
                let url = server.url();
                (prefix, Some(server), url, initial_phase())
            }
            Err(_) => (
                String::new(),
                None,
                String::new(),
                SurfacePhase::PageUnavailable,
            ),
        };
        let mut surface = Self {
            tokens,
            ax_id: ax_id.into(),
            ax_label: ax_label.into(),
            panel_clip: None,
            corner_radius_px: conn_ui::chrome::CARD_BODY_RADIUS_PX,
            prefix: Rc::new(RefCell::new(prefix)),
            page_url,
            page_server,
            focus_handle: cx.focus_handle(),
            #[cfg(any(test, feature = "test-support"))]
            last_release: None,
            #[cfg(any(test, feature = "test-support"))]
            last_move: None,
            #[cfg(any(test, feature = "test-support"))]
            sent_pointer: Vec::new(),
            view: Rc::new(RefCell::new(None)),
            reattach: Rc::new(Cell::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            page_for_test: None,
            annotator_surface: None,
            hit_tester: Rc::new(RefCell::new(None)),
            rendered_frame: None,
            wheel: conn_web::WheelAccumulator::default(),
            pinch_wheel: None,
            last_bounds: Rc::new(Cell::new(None)),
            last_scale: Rc::new(Cell::new(window.scale_factor().max(1.0))),
            applied_size: Rc::new(Cell::new(None)),
            applied_hidden: Rc::new(Cell::new(None)),
            creating_view: Rc::new(Cell::new(false)),
            visible: Rc::new(Cell::new(true)),
            view_while_hidden: Rc::new(Cell::new(false)),
            hidden_mode: Rc::new(Cell::new(HiddenMode::Suspend)),
            navigation_origin: Rc::new(RefCell::new(None)),
            request_policy: Rc::new(RefCell::new(None)),
            document_start_script: Rc::new(RefCell::new(None)),
            profile: BrowserProfile::Shared,
            report_load_failures: Rc::new(Cell::new(false)),
            load_state: PageLoadState::default(),
            phase,
            polling_runtime: false,
            wake_task: None,
            event_task: None,
        };
        // Only a newer frame frees the one before, so a surface that goes (its row scrolled out
        // or its card unmounted) frees its last frame from the window atlas here.
        cx.on_release(|this: &mut Self, cx| {
            this.hit_tester.borrow_mut().take();
            if let Some(surface) = &this.annotator_surface {
                annotator_surfaces::remove(&surface.id);
            }
            if let Some((_, image)) = this.rendered_frame.take() {
                cx.defer(move |cx| cx.drop_image(image, None));
            }
        })
        .detach();
        surface.start_runtime(cx);
        surface
    }

    /// Loads a web panel’s URL directly in `profile` and clips its frames to the enclosing shell
    /// card.
    #[expect(
        clippy::too_many_arguments,
        reason = "the profile is required up front so a panel page never opens in another one"
    )]
    pub fn new_url(
        page_url: String,
        profile: BrowserProfile,
        ax_id: impl Into<SharedString>,
        ax_label: impl Into<SharedString>,
        card_clip: conn_ui::chrome::CardClip,
        tokens: Tokens,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new_url_scaled(
            page_url,
            profile,
            ax_id,
            ax_label,
            card_clip,
            tokens,
            window.scale_factor(),
            cx,
        )
    }

    /// [`IsolatedSurface::new_url`] without a window, at device scale `scale` until the first
    /// paint reads the window's: for a surface its owner replaces outside a window update.
    #[expect(
        clippy::too_many_arguments,
        reason = "the surface's whole configuration"
    )]
    pub fn new_url_scaled(
        page_url: String,
        profile: BrowserProfile,
        ax_id: impl Into<SharedString>,
        ax_label: impl Into<SharedString>,
        card_clip: conn_ui::chrome::CardClip,
        tokens: Tokens,
        scale: f32,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let phase = if page_url.is_empty() {
            SurfacePhase::PageUnavailable
        } else {
            initial_phase()
        };
        let mut surface = Self {
            tokens,
            ax_id: ax_id.into(),
            ax_label: ax_label.into(),
            panel_clip: Some(card_clip),
            corner_radius_px: conn_ui::chrome::CARD_BODY_RADIUS_PX,
            prefix: Rc::new(RefCell::new(String::new())),
            page_url,
            page_server: None,
            focus_handle: cx.focus_handle(),
            #[cfg(any(test, feature = "test-support"))]
            last_release: None,
            #[cfg(any(test, feature = "test-support"))]
            last_move: None,
            #[cfg(any(test, feature = "test-support"))]
            sent_pointer: Vec::new(),
            view: Rc::new(RefCell::new(None)),
            reattach: Rc::new(Cell::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            page_for_test: None,
            annotator_surface: None,
            hit_tester: Rc::new(RefCell::new(None)),
            rendered_frame: None,
            wheel: conn_web::WheelAccumulator::default(),
            pinch_wheel: None,
            last_bounds: Rc::new(Cell::new(None)),
            last_scale: Rc::new(Cell::new(scale.max(1.0))),
            applied_size: Rc::new(Cell::new(None)),
            applied_hidden: Rc::new(Cell::new(None)),
            creating_view: Rc::new(Cell::new(false)),
            visible: Rc::new(Cell::new(true)),
            view_while_hidden: Rc::new(Cell::new(false)),
            hidden_mode: Rc::new(Cell::new(HiddenMode::Suspend)),
            navigation_origin: Rc::new(RefCell::new(None)),
            request_policy: Rc::new(RefCell::new(None)),
            document_start_script: Rc::new(RefCell::new(None)),
            profile,
            report_load_failures: Rc::new(Cell::new(false)),
            load_state: PageLoadState::default(),
            phase,
            polling_runtime: false,
            wake_task: None,
            event_task: None,
        };
        cx.on_release(|this: &mut Self, cx| {
            this.hit_tester.borrow_mut().take();
            if let Some(surface) = &this.annotator_surface {
                annotator_surfaces::remove(&surface.id);
            }
            if let Some((_, image)) = this.rendered_frame.take() {
                cx.defer(move |cx| cx.drop_image(image, None));
            }
        })
        .detach();
        surface.start_runtime(cx);
        surface
    }

    pub(crate) fn set_annotator_surface(
        &mut self,
        id: String,
        label: String,
        state: annotator_surfaces::SurfaceState,
    ) {
        if let Some(previous) = &self.annotator_surface {
            annotator_surfaces::remove(&previous.id);
        }
        self.annotator_surface = Some(PanelSurface { id, label, state });
    }

    /// Takes the page out of the Annotator's reach.
    pub(crate) fn withhold_from_annotator(&mut self) {
        if let Some(surface) = self.annotator_surface.take() {
            annotator_surfaces::remove(&surface.id);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn offers_annotator(&self) -> bool {
        self.annotator_surface.is_some()
    }

    /// The same Web Panel can change serving tabs without loading another document.
    pub(crate) fn invalidate_annotator(&self, cx: &mut Context<'_, Self>) {
        if let Some(surface) = &self.annotator_surface {
            surface.state.invalidate();
            cx.notify();
        }
    }

    /// Takes over `page`, left by an earlier Conn in the host process `incarnation`,
    /// instead of making a page, when the view is made: the host's check and the attach use one
    /// captured session, so a restarted host's page of the same id is never taken.
    /// [`SurfaceEvent::Reattached`] or [`SurfaceEvent::ReattachFailed`] tells how it went.
    pub fn reattach_page(
        &mut self,
        incarnation: conn_web::ipc::ProcessIncarnation,
        page: conn_web_proto::PageId,
    ) {
        self.reattach.set(Some((incarnation, page)));
    }

    /// Where the page lives and what it shows, once the view exists.
    #[must_use]
    pub fn page_record(&self) -> Option<PageRecord> {
        let view = self.view.borrow();
        let view = view.as_ref()?;
        let (document, nav_seq) = view.navigation().unwrap_or((None, 0));
        Some(PageRecord {
            page: view.page_id(),
            document,
            nav_seq,
            url: view.url(),
            incarnation: view.host_incarnation(),
        })
    }

    /// Returns a clone of the live CEF CDP handle once the offscreen view has been created.
    #[must_use]
    pub fn cdp(&self) -> Option<conn_web::CdpHandle> {
        self.view.borrow().as_ref().and_then(HostView::cdp)
    }

    /// The page's automation channel once the offscreen view exists, for the preview host.
    #[must_use]
    pub fn control(&self) -> Option<conn_web::host_runtime::HostPageControl> {
        self.view.borrow().as_ref().and_then(HostView::control)
    }

    /// Sets the per-surface random console prefix used to receive JSON messages via
    /// [`SurfaceEvent::Message`]. Call before the CEF view is created.
    pub fn set_console_prefix(&mut self, prefix: String) {
        *self.prefix.borrow_mut() = prefix;
    }

    /// Runs `source` in the page's main world before its own scripts, in every main-frame
    /// document of exactly `origin`. Call before the view is made; it takes effect on the next.
    pub fn set_document_start_script(&mut self, origin: String, source: String) {
        *self.document_start_script.borrow_mut() = Some(UserScript {
            id: "conn-document-start".to_owned(),
            source,
            run_at: ScriptRunAt::DocumentStart,
            world: ScriptWorld::Main,
            origins: vec![origin],
            all_frames: false,
        });
    }

    /// Holds the page to `policy` from its first request: Chromium cancels every navigation,
    /// redirect, subresource, fetch/XHR, WebSocket and popup the policy refuses before it
    /// leaves. Only web panels set one. Call before the view is made; a view that exists keeps
    /// the policy it was made with, so this takes effect on the next view.
    pub fn set_request_policy(&mut self, policy: Arc<dyn RequestPolicy>) {
        *self.request_policy.borrow_mut() = Some(policy);
    }

    /// The network policy the page's view is made with.
    #[must_use]
    pub fn request_policy(&self) -> SurfaceRequestPolicy {
        self.request_policy.borrow().clone()
    }

    /// Holds the page's main frame to `origin`: Chromium cancels every navigation and redirect
    /// off it before it commits, and a user's click there becomes [`SurfaceEvent::OpenTab`].
    pub fn set_navigation_origin(&mut self, origin: Option<String>) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.set_navigation_origin(origin.clone());
        }
        *self.navigation_origin.borrow_mut() = origin;
    }

    /// Keeps the page running while the surface is hidden, as an open web panel must: its
    /// timers, event streams and bridge calls go on, while it paints nothing, is muted and
    /// loses focus. Other surfaces suspend their page when hidden, as a background tab does.
    pub fn keep_running_while_hidden(&mut self) {
        self.hidden_mode.set(HiddenMode::KeepRunning);
        if let Some(view) = self.view.borrow().as_ref() {
            view.set_hidden_mode(HiddenMode::KeepRunning);
        }
    }

    /// What hiding does to the page.
    #[must_use]
    pub fn hidden_mode(&self) -> HiddenMode {
        self.hidden_mode.get()
    }

    /// Reports the main frame's failures as [`SurfaceEvent::LoadFailed`] and sends
    /// [`SurfaceEvent::PageLoaded`] only for a page that loaded. Call before the view is made.
    pub fn report_load_failures(&mut self) {
        self.report_load_failures.set(true);
    }

    /// Why the page did not load, while it has not (surfaces that report load failures only).
    #[must_use]
    pub fn load_failure(&self) -> Option<&PageFailure> {
        self.load_state.failure()
    }

    /// The page this surface controls and a handle on its commands, for an update handover.
    #[must_use]
    pub fn handover_page(&self) -> Option<HandoverPage> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(page) = self.page_for_test {
            return Some(HandoverPage { page, client: None });
        }
        self.view.borrow().as_ref().map(HandoverPage::of)
    }

    /// Whether the page has the keyboard.
    #[must_use]
    pub fn has_keyboard(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    /// Makes this surface stand in for one whose view shows `page`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_page_for_test(&mut self, page: Option<conn_web_proto::PageId>) {
        self.page_for_test = page;
    }

    /// The frame on screen now, so a placeholder can stand in for this page elsewhere.
    #[must_use]
    pub fn drawn_frame(&self) -> Option<Arc<RenderImage>> {
        self.rendered_frame
            .as_ref()
            .map(|(_, image)| Arc::clone(image))
    }

    /// Takes one stamped report of Chromium's main-frame load callbacks, as the view's callbacks
    /// deliver them on the main thread, and tells the owner what changed.
    fn apply_load_report(&mut self, report: LoadReport, cx: &mut Context<'_, Self>) {
        match self.load_state.apply(report) {
            Some(LoadOutcome::Loaded { url }) => {
                cx.emit(SurfaceEvent::PageLoaded { url });
                cx.notify();
            }
            Some(LoadOutcome::Failed(failure)) => {
                cx.emit(SurfaceEvent::LoadFailed(failure));
                cx.notify();
            }
            None => {}
        }
    }

    /// Delivers `report` through the same path as Chromium's callbacks.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_report_for_test(&mut self, report: LoadReport, cx: &mut Context<'_, Self>) {
        self.apply_load_report(report, cx);
    }

    /// The stamp Chromium's callbacks use, to make reports as they do.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_stamp_for_test(&self) -> conn_web::LoadStamp {
        self.load_state.stamp()
    }

    /// Makes or reattaches the page while hidden, at `bounds` until the surface is laid out.
    pub fn make_view_while_hidden(&mut self, bounds: WebRect, cx: &mut Context<'_, Self>) {
        self.view_while_hidden.set(true);
        if self.last_bounds.get().is_none() {
            self.last_bounds.set(Some(bounds));
        }
        if self.view.borrow().is_none() {
            self.start_runtime(cx);
        }
    }

    /// Returns an error message when this surface cannot load its page (for example, Chromium
    /// failed to start or is disabled in tests).
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<String> {
        match &self.phase {
            SurfacePhase::Failed(why) => Some(why.clone()),
            SurfacePhase::PageUnavailable => Some("Web panel page is unavailable.".to_owned()),
            SurfacePhase::ProfileUnavailable(why) => Some(profile_failure_message(why)),
            SurfacePhase::Idle
            | SurfacePhase::Downloading(_)
            | SurfacePhase::Starting
            | SurfacePhase::Running => None,
        }
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens;
        cx.notify();
    }

    /// Hidden surfaces stop painting and mute; showing one starts the runtime if it had not.
    /// Whether the surface is shown.
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible.get()
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        if self.visible.get() == visible {
            return;
        }
        self.visible.set(visible);
        if visible {
            self.start_runtime(cx);
        } else {
            apply_hidden(&self.view, &self.applied_hidden, true);
            if let Some(surface) = &self.annotator_surface {
                annotator_surfaces::remove(&surface.id);
            }
        }
        cx.notify();
    }

    pub fn has_view(&self) -> bool {
        self.view.borrow().is_some()
    }

    /// Gives the page keyboard focus, as a click in it does. An owner's control that acts on
    /// the page calls it, so the page's own shortcuts work next.
    pub fn focus(&self, window: &mut Window, cx: &mut gpui_kit::App) {
        window.focus(&self.focus_handle, cx);
        if let Some(view) = self.view.borrow().as_ref() {
            view.set_focus(true);
        }
    }

    /// Runs `code` in the host page. The owner builds it from trusted text and JSON only.
    pub fn run_js(&self, code: &str) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(code);
        }
    }

    /// Runs `code` once in the document this surface serves itself, also when Chromium reports
    /// that document's load before its commit. The answer arrives when the script ran to its end;
    /// the channel closes without one when it did not, or when there is no page to run it in.
    pub fn run_in_host_page(&self, code: &str) -> futures::channel::oneshot::Receiver<()> {
        let (completed, answer) = futures::channel::oneshot::channel();
        if let (Some(view), Some(server)) = (self.view.borrow().as_ref(), &self.page_server) {
            view.execute_in_origin(&server.origin(), code, move || {
                let _ = completed.send(());
            });
        }
        answer
    }

    /// The address the page is at or loads next.
    #[cfg(any(test, feature = "test-support"))]
    pub fn page_url_for_test(&self) -> &str {
        &self.page_url
    }

    /// The host page's address and origin.
    #[cfg(any(test, feature = "test-support"))]
    pub fn host_page_for_test(&self) -> Option<(String, String)> {
        self.page_server
            .as_ref()
            .map(|server| (server.url(), server.origin()))
    }

    /// Whether Chromium is still being downloaded, which no page load can outrun.
    #[must_use]
    pub fn is_downloading(&self) -> bool {
        matches!(self.phase, SurfacePhase::Downloading(_))
    }

    /// Loads the host page again, which replaces everything the previous one held. Callbacks
    /// of the load before it no longer count.
    pub fn reload_page(&mut self, cx: &mut Context<'_, Self>) {
        self.load_state.begin_attempt();
        if let Some(view) = self.view.borrow().as_ref() {
            if is_part_of(&self.page_url, &view.url()) {
                // Chromium only scrolls to a part of the document it shows: nothing would load.
                view.reload();
            } else {
                view.load_url(&self.page_url);
            }
            return;
        }
        // The page went with its host: make a new one.
        self.start_runtime(cx);
    }

    /// Loads `url` in place of the host page's address, which it becomes, now or when the page is
    /// first made. Whether a new document loads: another part of the shown one loads none.
    pub fn open_address(&mut self, url: String) -> bool {
        let document = |url: &str| document_and_part(url).map(|(document, _)| document);
        let within = document(&url).is_some_and(|new| document(&self.page_url) == Some(new));
        self.page_url = url;
        let view = self.view.borrow();
        let Some(view) = view.as_ref() else {
            return true;
        };
        if !within {
            self.load_state.begin_attempt();
        }
        view.load_url(&self.page_url);
        !within
    }

    fn start_runtime(&mut self, cx: &mut Context<'_, Self>) {
        // Without a page URL there is nothing to load, so Chromium has nothing to start for.
        if self.page_url.is_empty() {
            return;
        }
        if self.view.borrow().is_some() {
            apply_hidden(&self.view, &self.applied_hidden, !self.visible.get());
            return;
        }
        if runtime_running(cx) {
            self.phase = SurfacePhase::Running;
            self.maybe_create_view_deferred(cx);
        } else if runtime_warmup::disabled() {
            self.phase = SurfacePhase::Failed("Chromium is turned off in this run".into());
        } else {
            // The launch warm-up is normally under way; this joins it, or retries after a failure.
            runtime_warmup::begin(cx);
            self.phase = pending_phase(&runtime_warmup::state());
            self.poll_runtime_ready(cx);
        }
        cx.notify();
    }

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
                    (WebRuntimeState::Running, _) => Some(SurfacePhase::Running),
                    (_, Some(why)) => Some(SurfacePhase::Failed(why)),
                    (WebRuntimeState::Failed(why), None) if !runtime_warmup::active() => {
                        Some(SurfacePhase::Failed(why.clone()))
                    }
                    (WebRuntimeState::Starting, None)
                        if starting_since
                            .get_or_insert_with(std::time::Instant::now)
                            .elapsed()
                            > Duration::from_secs(60) =>
                    {
                        Some(SurfacePhase::Failed(
                            "timed out waiting for Chromium to start".into(),
                        ))
                    }
                    _ => None,
                };
                let alive = this.update(cx, |surface, cx| {
                    let phase = finished.clone().unwrap_or_else(|| pending_phase(&state));
                    let ready = matches!(phase, SurfacePhase::Running);
                    if surface.phase != phase {
                        surface.phase = phase;
                        cx.notify();
                    }
                    if finished.is_some() {
                        surface.polling_runtime = false;
                        if ready {
                            surface.maybe_create_view_deferred(cx);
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
        let prefix = self.prefix.clone();
        let view_slot = self.view.clone();
        let hit_tester_slot = self.hit_tester.clone();
        let annotator = self
            .annotator_surface
            .as_ref()
            .map(|surface| surface.state.clone());
        let creating_flag = self.creating_view.clone();
        let last_bounds = self.last_bounds.clone();
        let last_scale = self.last_scale.clone();
        let visible = self.visible.clone();
        let view_while_hidden = self.view_while_hidden.clone();
        let hidden_mode = self.hidden_mode.clone();
        let applied_hidden = self.applied_hidden.clone();
        let navigation_origin = self.navigation_origin.clone();
        let request_policy = self.request_policy.clone();
        let document_start_script = self.document_start_script.clone();
        let profile = self.profile.clone();
        let report_load_failures = self.report_load_failures.get();
        let load_stamp = self.load_state.stamp();
        let entity = cx.entity().downgrade();
        let reattach = self.reattach.clone();

        // Defer HostView creation until after GPUI finishes the current frame; the host makes the
        // page off the UI thread.
        cx.defer(move |cx| {
            if view_slot.borrow().is_some()
                || entity.upgrade().is_none()
                || !(visible.get() || view_while_hidden.get())
            {
                creating_flag.set(false);
                return;
            }
            // Read now, not when the view was asked for: the owner may send it elsewhere after.
            let page_url = entity
                .upgrade()
                .map(|surface| surface.read(cx).page_url.clone())
                .unwrap_or_default();
            // Only consume the record once the deferred open can actually run.
            let reattach = reattach.take();
            if reattach.is_some() {
                // Permission to reclaim a parked page doesn't extend to creating a replacement.
                view_while_hidden.set(false);
            }
            let rect = last_bounds.get().unwrap_or(bounds);
            let scale = last_scale.get().max(1.0);
            let policy = request_policy.borrow().clone();
            let console_prefix = prefix.borrow().clone();
            let console_prefix_for_policy = console_prefix.clone();
            let popups = navigation_origin.borrow().is_some();
            let script = document_start_script.borrow().clone();
            let finish = move |opened: ViewOpen, cx: &mut gpui_kit::App| {
                creating_flag.set(false);
                let reattached = matches!(opened, ViewOpen::Reattached(_));
                match opened {
                    #[cfg(test)]
                    ViewOpen::TestEvent(event) => {
                        if let Some(surface) = entity.upgrade() {
                            surface.update(cx, |_, cx| cx.emit(event));
                        }
                    }
                    ViewOpen::Created(Ok(browser_view))
                    | ViewOpen::Reattached(Ok(browser_view)) => {
                        // A surface that went while its page was being made closes the page.
                        if view_slot.borrow().is_some() || entity.upgrade().is_none() {
                            return;
                        }
                        // Capacity 1 coalesces frame bursts into one repaint without a busy loop.
                        let (wake_tx, mut wake_rx) = tokio::sync::mpsc::channel::<()>(1);
                        browser_view.on_frame(move || {
                            let _ = wake_tx.try_send(());
                        });

                        let (event_tx, mut event_rx) =
                            tokio::sync::mpsc::channel::<Incoming>(EVENT_QUEUE);
                        let console_tx = event_tx.clone();
                        browser_view.on_console_message(move |message| {
                            if console_prefix.is_empty() {
                                return false;
                            }
                            let Some(rest) = message.strip_prefix(console_prefix.as_str()) else {
                                return false;
                            };
                            if rest.len() <= MAX_CONSOLE_BYTES
                                && let Ok(value) = serde_json::from_str::<Value>(rest)
                            {
                                let _ = console_tx
                                    .try_send(Incoming::Event(SurfaceEvent::Message(value)));
                            }
                            true
                        });
                        let closed_tx = event_tx.clone();
                        browser_view.on_closed(move |reason| {
                            let _ = closed_tx.try_send(Incoming::Closed(reason));
                        });
                        // Read now, not when the view was asked for: the owner may set it after.
                        let navigation_origin = navigation_origin.borrow().clone();
                        if navigation_origin.is_some() {
                            let tab_tx = event_tx.clone();
                            browser_view.on_open_tab(move |request| {
                                let _ = tab_tx
                                    .try_send(Incoming::Event(SurfaceEvent::OpenTab(request)));
                            });
                            browser_view.set_navigation_origin(navigation_origin);
                            let address_tx = event_tx.clone();
                            let address = annotator.clone();
                            browser_view.on_address_change(move |url| {
                                if let Some(state) = &address {
                                    state.address_changed(url);
                                }
                                let _ = address_tx.try_send(Incoming::Event(
                                    SurfaceEvent::AddressChanged {
                                        url: url.to_owned(),
                                    },
                                ));
                            });
                        }
                        // Load callbacks are stamped with the attempt current then, so one queued
                        // before a Retry cannot count for the Retry.
                        let load_tx = report_load_failures.then(|| event_tx.clone());
                        let start_annotator = annotator.clone();
                        let start_tx = load_tx.clone();
                        let start_stamp = load_stamp.clone();
                        if start_annotator.is_some() || start_tx.is_some() {
                            browser_view.on_load_start(move |url| {
                                if let Some(state) = &start_annotator {
                                    state.load_started(url);
                                }
                                if let Some(tx) = &start_tx {
                                    let report = start_stamp.report(LoadSignal::Started);
                                    let _ = tx.try_send(Incoming::Load(report));
                                }
                            });
                        }
                        if let Some(tx) = load_tx.clone() {
                            let error_stamp = load_stamp.clone();
                            browser_view.on_load_error(move |error, main_frame| {
                                let report = error_stamp.report(LoadSignal::Failed {
                                    error: error.clone(),
                                    main_frame,
                                });
                                let _ = tx.try_send(Incoming::Load(report));
                            });
                        }
                        let reattach_tx = event_tx.clone();
                        browser_view.on_load_end(move |url, status| {
                            if let Some(state) = &annotator {
                                state.address_changed(url);
                            }
                            if let Some(tx) = &load_tx {
                                let report = load_stamp.report(LoadSignal::Finished {
                                    url: url.to_owned(),
                                    status,
                                });
                                let _ = tx.try_send(Incoming::Load(report));
                            } else {
                                let _ =
                                    event_tx.try_send(Incoming::Event(SurfaceEvent::PageLoaded {
                                        url: url.to_owned(),
                                    }));
                            }
                        });

                        let hidden = !visible.get();
                        browser_view.set_hidden_mode(hidden_mode.get());
                        browser_view.set_hidden(hidden);
                        applied_hidden.set(Some(hidden));
                        *hit_tester_slot.borrow_mut() =
                            browser_view.cdp().map(annotator_surfaces::cdp_hit_tester);
                        // Load milestones reach CDP listeners (the agent driver waits on them).
                        browser_view.cdp_subscribe(&["Page"]);
                        browser_view.resume_events();
                        if reattached {
                            crate::handover_queue::deliver_held(&browser_view);
                        }
                        let record = PageRecord {
                            page: browser_view.page_id(),
                            document: browser_view.navigation().and_then(|(document, _)| document),
                            nav_seq: browser_view.navigation().map_or(0, |(_, seq)| seq),
                            url: browser_view.url(),
                            incarnation: browser_view.host_incarnation(),
                        };
                        *view_slot.borrow_mut() = Some(browser_view);
                        if reattached {
                            let _ = reattach_tx
                                .try_send(Incoming::Event(SurfaceEvent::Reattached(record)));
                        }

                        if let Some(surface) = entity.upgrade() {
                            surface.update(cx, |surface, cx| {
                                surface.phase = SurfacePhase::Running;
                                surface.wake_task = Some(cx.spawn(async move |this, cx| {
                                    while wake_rx.recv().await.is_some() {
                                        if this.update(cx, |_surface, cx| cx.notify()).is_err() {
                                            break;
                                        }
                                    }
                                }));
                                surface.event_task = Some(cx.spawn(async move |this, cx| {
                                    while let Some(incoming) = event_rx.recv().await {
                                        let delivered =
                                            this.update(cx, |surface, cx| match incoming {
                                                Incoming::Event(event) => cx.emit(event),
                                                Incoming::Load(report) => {
                                                    surface.apply_load_report(report, cx);
                                                }
                                                Incoming::Closed(reason) => {
                                                    surface.page_closed(reason, cx);
                                                }
                                            });
                                        if delivered.is_err() {
                                            break;
                                        }
                                    }
                                }));
                                cx.notify();
                            });
                        }
                    }
                    ViewOpen::Reattached(Err(err)) => {
                        let reason = match err {
                            ReattachError::UnknownPage => "page expired",
                            ReattachError::IncarnationChanged => "host replaced",
                            ReattachError::NotRunning => "host not running",
                            ReattachError::Failed(_) => "attach failed",
                        };
                        log::info!("the panel's page could not be taken over: {reason}");
                        if let Some(surface) = entity.upgrade() {
                            surface.update(cx, |surface, cx| {
                                cx.emit(SurfaceEvent::ReattachFailed);
                                // The owner may have shown the panel while the attach was pending.
                                if surface.is_visible() || surface.view_while_hidden.get() {
                                    surface.maybe_create_view_deferred(cx);
                                }
                            });
                        }
                    }
                    ViewOpen::Created(Err(err)) => {
                        // A panel whose profile cannot open shows that, and gets no view anywhere
                        // else.
                        let phase = match err {
                            WebError::Profile(why) => SurfacePhase::ProfileUnavailable(why),
                            other => SurfacePhase::Failed(other.to_string()),
                        };
                        if let Some(surface) = entity.upgrade() {
                            surface.update(cx, |surface, cx| {
                                surface.phase = phase;
                                cx.notify();
                            });
                        }
                    }
                }
            };
            #[cfg(test)]
            if let Some(host) = cx.try_global::<TestPageHost>() {
                let opened = match reattach.map(host.0) {
                    Some(Ok(record)) => ViewOpen::TestEvent(SurfaceEvent::Reattached(record)),
                    Some(Err(err)) => ViewOpen::Reattached(Err(err)),
                    None => ViewOpen::TestEvent(SurfaceEvent::PageLoaded { url: page_url }),
                };
                finish(opened, cx);
                return;
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(view) = reattach.and_then(|(incarnation, page)| {
                crate::handover_observer::take_promoted_view(incarnation, page)
            }) {
                finish(ViewOpen::Reattached(Ok(view)), cx);
                return;
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(opener) = cx.try_global::<TestViewOpener>() {
                let opened = ViewOpen::Created((opener.0)(&profile, &policy));
                finish(opened, cx);
                return;
            }
            let mut request = ViewRequest::new(rect, scale, &page_url, &profile);
            request.policy = surface_policy(&policy, &console_prefix_for_policy, popups, script);
            let pending = cx.background_executor().spawn(async move {
                let runtime = HostRuntime::global();
                if let Some((incarnation, page)) = reattach {
                    // A page a handover already promoted for this copy is reused as is.
                    if let Some(view) =
                        crate::handover_observer::take_promoted_view(incarnation, page)
                    {
                        return ViewOpen::Reattached(Ok(view));
                    }
                    return ViewOpen::Reattached(runtime.attach_view_for_incarnation(
                        incarnation,
                        page,
                        rect,
                        scale,
                    ));
                }
                ViewOpen::Created(runtime.create_view(request))
            });
            cx.spawn(async move |cx| {
                let opened = pending.await;
                cx.update(|cx| finish(opened, cx));
            })
            .detach();
        });
    }

    /// The page closed under the surface: the host closed it, it crashed, or the host died. The
    /// surface shows why; showing it again, or a Retry, makes a new page.
    fn page_closed(&mut self, reason: CloseReason, cx: &mut Context<'_, Self>) {
        self.hit_tester.borrow_mut().take();
        self.view.borrow_mut().take();
        self.applied_hidden.set(None);
        self.applied_size.set(None);
        self.wake_task = None;
        self.phase = SurfacePhase::Failed(match reason {
            CloseReason::Crashed => "The page stopped unexpectedly. Retry to load it again.".into(),
            CloseReason::HostShutdown => "The browser was shut down.".into(),
            CloseReason::Closed | CloseReason::Evicted => "The page was closed.".into(),
        });
        cx.notify();
    }

    #[cfg(all(
        any(test, feature = "test-support"),
        target_os = "macos",
        feature = "panel-api"
    ))]
    pub fn set_frame_for_test(
        &mut self,
        frame: Option<Arc<RenderImage>>,
        cx: &mut Context<'_, Self>,
    ) {
        self.rendered_frame = frame.map(|image| (1, image));
        cx.notify();
    }

    /// Pulls a new BGRA frame from CEF only when its generation advances.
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
            view.frame_if_newer(last_gen)
        };
        let Some(snapshot) = snapshot else {
            return;
        };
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn page_origin_for_test(&self) -> Option<Point<Pixels>> {
        let bounds = self.last_bounds.get()?;
        Some(gpui_kit::point(px(bounds.x), px(bounds.y)))
    }
}

/// What a panel whose own browser profile cannot open shows, and tells agents.
fn profile_failure_message(why: &str) -> String {
    format!("Couldn't open this panel's private browser storage: {why}")
}

fn wheel_phase(phase: TouchPhase) -> conn_web::WheelPhase {
    match phase {
        TouchPhase::Started => conn_web::WheelPhase::Began,
        TouchPhase::Moved => conn_web::WheelPhase::Changed,
        TouchPhase::Ended | TouchPhase::Cancelled => conn_web::WheelPhase::Ended,
    }
}

impl crate::web_pointer::WebPointer for IsolatedSurface {
    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        window.focus(&self.focus_handle, cx);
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
        conn_ui::activity::note_user_input();
        cx.emit(SurfaceEvent::UserInput { typed: false });
    }

    fn handle_mouse_up(&mut self, event: &MouseUpEvent) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(button) = map_mouse_button(event.button) else {
            return;
        };
        self.note_sent("up", x, y);
        #[cfg(any(test, feature = "test-support"))]
        {
            self.last_release = Some(event.position);
        }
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
        #[cfg(any(test, feature = "test-support"))]
        {
            self.last_move = Some((event.position, leave));
        }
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
        // A trackpad's fractions carry to the next event instead of rounding away.
        let (dx, dy, precise) = match event.delta {
            ScrollDelta::Pixels(p) => {
                let phase = wheel_phase(event.touch_phase);
                let now = std::time::Instant::now();
                let (dx, dy) = self
                    .wheel
                    .accumulate(f32::from(p.x), f32::from(p.y), phase, now);
                (dx, dy, true)
            }
            ScrollDelta::Lines(l) => {
                self.wheel.reset();
                (
                    (l.x * SCROLL_LINE_PX).round() as i32,
                    (l.y * SCROLL_LINE_PX).round() as i32,
                    false,
                )
            }
        };
        if dx == 0 && dy == 0 {
            return;
        }
        if let Some(view) = self.view.borrow().as_ref() {
            let modifiers = map_modifiers(event.modifiers, None, false);
            if precise {
                view.send_precise_mouse_wheel(x, y, dx, dy, modifiers);
            } else {
                view.send_mouse_wheel(x, y, dx, dy, modifiers);
            }
        }
    }
}

impl IsolatedSurface {
    fn handle_pinch(&mut self, event: &gpui_kit::PinchEvent) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(wheel) = &mut self.pinch_wheel else {
            return;
        };
        // CEF wheel Y points up. The canvas maps DOM deltaY back to scale with exp(-dy / 100).
        let pixels = 100.0 * event.delta.ln_1p();
        let (_, dy) = wheel.accumulate(
            0.0,
            pixels,
            wheel_phase(event.phase),
            std::time::Instant::now(),
        );
        if dy != 0
            && let Some(view) = self.view.borrow().as_ref()
        {
            let mut modifiers = map_modifiers(event.modifiers, None, false);
            modifiers.control = true;
            view.send_precise_mouse_wheel(x, y, 0, dy, modifiers);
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
        cx.emit(SurfaceEvent::UserInput {
            typed: crate::web_keyboard::edits_text(&event.keystroke),
        });
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };
        let ks = &event.keystroke;

        // Standard macOS Cmd+edit shortcuts go straight to the focused frame.
        if let Some(command) = crate::web_keyboard::standard_edit_command(ks) {
            crate::web_keyboard::execute_edit_command(view, command);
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
}

impl Render for IsolatedSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.last_scale.set(window.scale_factor().max(1.0));
        if self.visible.get() {
            self.refresh_frame(cx);
        }

        let has_view = self.view.borrow().is_some();
        let cursor_style = self
            .view
            .borrow()
            .as_ref()
            .map_or(CursorStyle::Arrow, |view| map_cursor_style(view.cursor()));
        let current_image = self.rendered_frame.as_ref().map(|(_, image)| image.clone());
        let status_message = match &self.phase {
            SurfacePhase::Downloading(percent) => Some(format!("Downloading Chromium… {percent}%")),
            SurfacePhase::Starting | SurfacePhase::Idle => Some("Starting Chromium…".to_owned()),
            SurfacePhase::Failed(why) => Some(format!("Chromium failed: {why}")),
            SurfacePhase::PageUnavailable => Some("Couldn't start the local page.".to_owned()),
            SurfacePhase::ProfileUnavailable(why) => Some(profile_failure_message(why)),
            SurfacePhase::Running => None,
        }
        .filter(|_| !has_view);

        let view_for_prepaint = self.view.clone();
        let hit_tester_for_prepaint = self.hit_tester.clone();
        let annotator_surface = self.annotator_surface.clone();
        let last_bounds = self.last_bounds.clone();
        let last_scale = self.last_scale.clone();
        let should_create = matches!(self.phase, SurfacePhase::Running) && !has_view;
        let entity = cx.entity().downgrade();
        let visible = self.visible.clone();
        let applied_size = self.applied_size.clone();
        let applied_hidden = self.applied_hidden.clone();
        let panel_clip = self.panel_clip.clone();
        let corner_radius_px = self.corner_radius_px;

        let pointer_target = cx.entity().downgrade();
        let pinch_target = self.pinch_wheel.is_some().then(|| pointer_target.clone());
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
                    }
                    apply_hidden(
                        &view_for_prepaint,
                        &applied_hidden,
                        !(usable && visible.get()),
                    );
                } else if should_create && let Some(surface) = entity.upgrade() {
                    surface.update(cx, |surface, cx| surface.maybe_create_view_deferred(cx));
                }

                if let Some(surface) = annotator_surface.as_ref() {
                    if usable && visible.get() {
                        if let Some(tester) = hit_tester_for_prepaint.borrow().as_ref() {
                            annotator_surfaces::register(
                                &surface.id,
                                &surface.label,
                                &surface.state,
                                tester,
                                window,
                                bounds,
                                cx,
                            );
                        }
                    } else {
                        annotator_surfaces::remove(&surface.id);
                    }
                }
                window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal)
            },
            move |bounds, hitbox, window, cx| {
                let corners = panel_clip.as_ref().map_or_else(
                    || Corners::all(px(corner_radius_px)),
                    |clip| clip.frame_corners(bounds),
                );
                if let Some(target) = pinch_target {
                    let id = hitbox.id;
                    // GPUI's on_pinch tests hover, which is suppressed after a key press.
                    // Hit-test like wheel input so a pinch immediately after Cmd+0 still arrives.
                    window.on_mouse_event(
                        move |event: &gpui_kit::PinchEvent, phase, window, cx| {
                            if phase.bubble()
                                && id.should_handle_scroll(window)
                                && conn_ui::chrome::rounded_contains(
                                    bounds,
                                    corners,
                                    event.position,
                                )
                            {
                                let _ = target.update(cx, |surface, _| surface.handle_pinch(event));
                                cx.stop_propagation();
                            }
                        },
                    );
                }
                crate::web_pointer::listen(
                    pointer_target,
                    hitbox,
                    corners,
                    cursor_style,
                    window,
                    cx,
                );
                if let Some(image) = current_image.as_ref() {
                    let _ = window.paint_image(bounds, bounds, corners, image.clone(), 0, false);
                }
            },
        )
        .size_full();

        let mut container = div()
            .id(self.ax_id.clone())
            .a11y(
                gpui_kit::Role::Document,
                self.ax_id.clone(),
                self.ax_label.clone(),
            )
            .relative()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_key_down(event, window, cx);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
                this.handle_key_up(event, window, cx);
            }))
            .child(page_canvas);

        if let Some(message) = status_message {
            container = container.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(UI_TEXT_PX))
                    .line_height(px(UI_LINE_HEIGHT_PX))
                    .text_color(hsla(self.tokens.muted_foreground))
                    .child(message),
            );
        }
        container
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::shots;
    use conn_ui::chrome::{CardClip, card_corners};
    use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
    use gpui_kit::{Bounds, MouseButton, point};

    #[test]
    fn a_pending_start_does_not_show_the_failure_before_it() {
        let failed = WebRuntimeState::Failed("the host was lost".into());
        assert_eq!(pending_phase(&failed), SurfacePhase::Starting);
        assert_eq!(
            pending_phase(&WebRuntimeState::Downloading {
                progress_percent: 40
            }),
            SurfacePhase::Downloading(40)
        );
    }

    #[test]
    fn canvas_pinch_still_reaches_the_surface_after_a_keyboard_shortcut() {
        use gpui_kit::{InputEvent as _, PinchEvent};
        let mut ctx = shots::context();
        let tokens = shots::tokens_for("dark-ocean");
        let (window, _) = shots::open(&mut ctx, &tokens.clone(), (480.0, 320.0), move |w, cx| {
            IsolatedSurface::new_url(
                String::new(),
                BrowserProfile::Shared,
                "test.page",
                "Page",
                CardClip::default(),
                tokens,
                w,
                cx,
            )
            .with_pinch_zoom()
        });
        ctx.update_window(window, |_, w, cx| {
            let at = point(px(120.0), px(100.0));
            w.pointer_down(at, MouseButton::Left, cx);
            w.pointer_up(at, MouseButton::Left, cx);
            w.press("cmd-0", cx);
            assert!(
                w.last_input_was_keyboard(),
                "shortcut sets keyboard modality"
            );
            let pinch = PinchEvent {
                position: at,
                delta: 0.1,
                ..Default::default()
            };
            assert!(
                !w.dispatch_event(pinch.to_platform_input(), cx).propagate,
                "the canvas must handle pinch without requiring a mouse move"
            );
        })
        .unwrap();
    }

    /// A page inside a card of the timeline keeps corners of its own, wherever it stands.
    #[test]
    fn a_page_without_a_card_clip_keeps_its_own_corners() {
        let mut ctx = shots::context();
        let tokens = shots::tokens_for("dark-ocean");
        let (window, surface) =
            shots::open(&mut ctx, &tokens.clone(), (480.0, 320.0), move |w, cx| {
                IsolatedSurface::new(|_| String::new(), "test.page", "Page", tokens, w, cx)
            });
        ctx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            let end = w.viewport_size();
            // 7px corners, those of the card's body: 2.05px on the diagonal.
            for (inset, inside) in [(1.5, false), (2.5, true)] {
                for corner in [
                    point(px(inset), px(inset)),
                    point(end.width - px(inset), end.height - px(inset)),
                ] {
                    let before = surface.read(cx).last_release;
                    w.pointer_down(corner, MouseButton::Left, cx);
                    w.pointer_up(corner, MouseButton::Left, cx);
                    let took = surface.read(cx).last_release != before;
                    assert_eq!(took, inside, "{corner:?}");
                }
            }
        })
        .unwrap();
    }

    #[test]
    fn clipped_corner_rejects_input_and_focus_but_finishes_an_inside_drag() {
        let mut ctx = shots::context();
        let tokens = shots::tokens_for("dark-ocean");
        let (window, surface) =
            shots::open(&mut ctx, &tokens.clone(), (480.0, 320.0), move |w, cx| {
                let clip = CardClip::default();
                clip.set(
                    Bounds::new(Point::default(), w.viewport_size()),
                    card_corners(&Default::default()),
                );
                IsolatedSurface::new_url(
                    String::new(),
                    BrowserProfile::Shared,
                    "test.page",
                    "Page",
                    clip,
                    tokens,
                    w,
                    cx,
                )
            });
        let inputs = Rc::new(Cell::new(0));
        let _subscription = ctx.update(|cx| {
            let inputs = inputs.clone();
            cx.subscribe(&surface, move |_, event: &SurfaceEvent, _| {
                if matches!(event, SurfaceEvent::UserInput { .. }) {
                    inputs.set(inputs.get() + 1);
                }
            })
        });
        // 14px corners: a curve that is 2px down at 7px from the side, and 4px on the diagonal.
        let outside = point(px(5.0), px(2.0));
        let inside = point(px(5.0), px(5.0));
        let button = MouseButton::Left;
        ctx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.pointer_move(outside, None, cx);
            assert_eq!(surface.read(cx).last_move, None);
            w.pointer_down(outside, button, cx);
            w.pointer_up(outside, button, cx);
            assert!(
                !surface.read(cx).focus_handle.is_focused(w),
                "shell click took web focus"
            );
            assert_eq!(
                surface.read(cx).last_release,
                None,
                "shell click reached the page"
            );
        })
        .unwrap();
        assert_eq!(inputs.get(), 0);
        // The other three corners are the card's too.
        ctx.update_window(window, |_, w, cx| {
            let end = w.viewport_size();
            for corner in [
                point(end.width - px(3.0), px(2.0)),
                point(px(2.0), end.height - px(3.0)),
                point(end.width - px(3.0), end.height - px(3.0)),
            ] {
                w.pointer_down(corner, button, cx);
                w.pointer_up(corner, button, cx);
                assert_eq!(surface.read(cx).last_release, None, "{corner:?}");
            }
        })
        .unwrap();
        assert_eq!(inputs.get(), 0);
        ctx.update_window(window, |_, w, cx| {
            w.pointer_down(inside, button, cx);
            assert!(surface.read(cx).focus_handle.is_focused(w));
            w.pointer_move(outside, Some(button), cx);
            assert_eq!(surface.read(cx).last_move, Some((outside, false)));
            w.pointer_up(outside, button, cx);
            assert_eq!(surface.read(cx).last_release, Some(outside));
            assert_eq!(surface.read(cx).last_move, Some((outside, true)));
        })
        .unwrap();
        assert_eq!(inputs.get(), 1);
    }
}
