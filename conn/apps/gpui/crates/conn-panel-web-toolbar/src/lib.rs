//! Framework-neutral web debug toolbar docked under browser pages and the API Client panel:
//! a bar of counters with flyout inspection panels. The data logic lives in
//! `conn_web_toolbar` (model, store, feed, layout); this crate renders the GPUI UI.
//!
//! Hover opens a panel, click pins it, and a pinned panel stays until it is clicked again.

#![forbid(unsafe_code)]

mod orbit;
mod panels;
mod parts;
#[cfg(test)]
mod render_tests;
mod requests;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use conn_theme::Tokens;
use conn_web::host_runtime::HostView as BrowserView;
use conn_web::{Rect as WebRect, ToolbarResponse};
use conn_web_toolbar::feed::{
    self, HIDE_PAGE_TOOLBAR_CSS, ResponseKind, TOOLBAR_HOST_NAME, ToolbarFeed, ToolbarMessage,
};
use conn_web_toolbar::layout::{
    PanelResize, TOOLBAR_SHEET_INSET, TableSort, panel_height_path, read_panel_height,
    save_panel_height,
};
use conn_web_toolbar::model::{
    self, ToolbarData, format_count, format_ms, has_query_issues, model_count, summarize,
};
use conn_web_toolbar::store::ToolbarStore;
use gpui_kit::component::h_flex;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AvailableSpace, Bounds, ClickEvent, Context, Corners, DispatchPhase, Entity, EventEmitter,
    FontWeight, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Render, Styled, Subscription, Task, Window, canvas, deferred, div, px,
    relative,
};

use self::parts::TEXT_PX;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome;
use conn_ui::color::to_hsla;
use conn_ui::icons;
use conn_ui::theme::hsla_alpha;
use gpui_kit::TestSupportExt as _;

pub use self::orbit::OrbitTool;
pub use self::requests::RequestTab;

/// The tab a browser panel's store uses: the page's own requests.
const PAGE_TAB: &str = "page";
/// `OPEN_DELAY_MS` / `CLOSE_DELAY_MS`.
const OPEN_DELAY: Duration = Duration::from_millis(75);
const CLOSE_DELAY: Duration = Duration::from_millis(120);
/// The undocked bar's height: a 1px top border, 7.5px padding twice and the 32px group.
const UNDOCKED_BAR_HEIGHT_PX: f32 = 48.0;
/// The timings, memory, queries and models.
const METRIC_COUNT: usize = 4;
/// Below this width the docked bar cuts a route's name shorter.
const SHORT_ROUTE_WIDTH: f32 = 400.0;
/// `@2xl`, `@3xl`, `@4xl` container widths of the bar.
pub const WIDTH_2XL: f32 = 672.0;
pub const WIDTH_3XL: f32 = 768.0;
pub const WIDTH_4XL: f32 = 896.0;

/// The panels the bar opens (`PANEL_IDS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PanelId {
    Requests,
    Request,
    Timings,
    Memory,
    Database,
    Models,
    Orbit,
    Environment,
}

impl PanelId {
    pub const fn key(self) -> &'static str {
        match self {
            Self::Requests => "requests",
            Self::Request => "request",
            Self::Timings => "timings",
            Self::Memory => "memory",
            Self::Database => "database",
            Self::Models => "models",
            Self::Orbit => "orbit",
            Self::Environment => "environment",
        }
    }
}

/// What the bar asks of the app around it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebToolbarEvent {
    /// A query's SQL for the Database panel (`openDatabaseQuery`).
    OpenQuery(String),
    /// A source link for Conn's Files panel: `file` is relative to the project root, and `line`
    /// is one-based, like `SourceLines`.
    OpenSource { file: String, line: Option<usize> },
}

impl EventEmitter<WebToolbarEvent> for WebToolbar {}

impl std::fmt::Debug for WebToolbar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebToolbar")
            .field("tab_key", &self.tab_key)
            .field("pinned", &self.pinned)
            .finish_non_exhaustive()
    }
}

/// Which sorted table a sort belongs to.
#[derive(Debug, Default)]
pub struct Sorts {
    pub requests: Option<TableSort>,
    pub cookies: Option<TableSort>,
    pub queries: Option<TableSort>,
    pub models: Option<TableSort>,
}

pub struct WebToolbar {
    pub tokens: Tokens,
    pub store: ToolbarStore,
    /// The store's tab of this bar: the page, or an API panel's project.
    tab_key: String,
    /// Where each request came from, so its payload loads from that app (API panel).
    origins: std::collections::HashMap<String, String>,
    feed: ToolbarFeed,
    /// The page's browser, to run the in-page details fetch.
    view: Rc<RefCell<Option<BrowserView>>>,
    /// The page area above the bar: the flyout may use its height.
    page_bounds: Rc<Cell<Option<WebRect>>>,
    bar_width: Rc<Cell<f32>>,
    frame_corners: Rc<dyn Fn(Bounds<Pixels>) -> Corners<Pixels>>,
    /// Drawn with the panel bars' shared controls (see [`Self::docked`]).
    docked: bool,
    /// Tests: how often the bar and its flyout were rendered.
    #[cfg(any(test, feature = "test-support"))]
    pub renders_for_test: usize,
    pinned: Option<PanelId>,
    hovered: Option<PanelId>,
    hover_task: Option<Task<()>>,
    resize: PanelResize,
    height_path: PathBuf,
    /// A resize drag: the pointer's start `y` and the height it began at.
    drag: Option<(f32, f32)>,
    pub request_tab: RequestTab,
    pub(crate) env_tab: panels::EnvironmentTab,
    pub(crate) query_filter: panels::QueryFilter,
    pub sorts: Sorts,
    pub search: Option<Entity<InputState>>,
    pub search_open: bool,
    pub props_open: HashSet<String>,
    /// Details already asked for since the current document started, so a summary is fetched
    /// once and a reply is only taken for a request this document asked about.
    details_requested: HashSet<String>,
    /// The page's `http(s)` origin, the only one its in-page details fetch may run on.
    page_origin: Option<String>,
    /// Counts the documents the page loaded: a details reply from an earlier one is dropped.
    navigation: u64,
    project_root: Option<PathBuf>,
    pub orbit: OrbitTool,
    _subscriptions: Vec<Subscription>,
}

fn config_dir() -> PathBuf {
    std::env::var_os("CONN_GPUI_CONFIG_DIR").map_or_else(
        || {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join("Library")
                .join("Application Support")
                .join("conn-gpui")
        },
        PathBuf::from,
    )
}

impl WebToolbar {
    pub fn new(
        tokens: Tokens,
        view: Rc<RefCell<Option<BrowserView>>>,
        page_bounds: Rc<Cell<Option<WebRect>>>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let height_path = panel_height_path(&config_dir());
        let preferred = read_panel_height(&height_path);
        let orbit = OrbitTool::new(cx);
        Self {
            tokens,
            store: ToolbarStore::default(),
            tab_key: PAGE_TAB.to_owned(),
            origins: std::collections::HashMap::new(),
            feed: ToolbarFeed::default(),
            view,
            page_bounds,
            bar_width: Rc::new(Cell::new(0.0)),
            frame_corners: Rc::new(|_| Corners::default()),
            docked: false,
            #[cfg(any(test, feature = "test-support"))]
            renders_for_test: 0,
            pinned: None,
            hovered: None,
            hover_task: None,
            resize: PanelResize {
                preferred,
                available: preferred,
            },
            height_path,
            drag: None,
            request_tab: RequestTab::Route,
            env_tab: panels::EnvironmentTab::Framework,
            query_filter: panels::QueryFilter::All,
            sorts: Sorts::default(),
            search: None,
            search_open: false,
            props_open: HashSet::new(),
            details_requested: HashSet::new(),
            page_origin: None,
            navigation: 0,
            project_root: None,
            orbit,
            _subscriptions: Vec::new(),
        }
    }

    /// Round the footer where it meets the enclosing browser card.
    pub fn with_frame_corners(
        mut self,
        corners: impl Fn(Bounds<Pixels>) -> Corners<Pixels> + 'static,
    ) -> Self {
        self.frame_corners = Rc::new(corners);
        self
    }

    /// Draws the bar as a panel's bottom bar (`chrome::bar`), with a flyout in line with its
    /// containers. A narrow one leaves out the versions and then whole metrics, never Orbit.
    #[must_use]
    pub const fn docked(mut self) -> Self {
        self.docked = true;
        self
    }

    /// The bar for its host's column. It is reused while only what is above it changes, so a page
    /// that paints frames does not render the bar and an open flyout again.
    pub fn element(bar: &Entity<Self>, cx: &gpui_kit::App) -> gpui_kit::AnyElement {
        let style = gpui_kit::StyleRefinement::default()
            .w_full()
            .h(px(bar.read(cx).height()))
            .flex_shrink_0();
        bar.clone().cached(style).into_any_element()
    }

    const fn height(&self) -> f32 {
        if self.docked {
            chrome::BAR_HEIGHT_PX
        } else {
            UNDOCKED_BAR_HEIGHT_PX
        }
    }

    /// Shows another tab of the store (the API panel keeps one per project).
    pub fn set_tab_key(&mut self, key: &str, cx: &mut Context<'_, Self>) {
        if self.tab_key != key {
            key.clone_into(&mut self.tab_key);
            self.close_panel();
            cx.notify();
        }
    }

    /// The response of an API-panel request: its toolbar data goes to the bar under the response
    /// (`receiveToolbarData` of `ApiPanel.tsx`). A response without toolbar data changes nothing.
    pub fn receive_api_response(
        &mut self,
        request: &conn_api_client::store::ApiRequestDraft,
        response: &conn_api_client::ApiResponse,
        cx: &mut Context<'_, Self>,
    ) {
        self.receive_http_response(&request.method, &request.url, response, cx);
    }

    /// Feeds toolbar headers from any HTTP response executed by an API client (`method`, `url`)
    /// into the bar. A response without toolbar data changes nothing.
    pub fn receive_http_response(
        &mut self,
        method: &str,
        url: &str,
        response: &conn_api_client::ApiResponse,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(receipt) =
            conn_web_toolbar::headers::toolbar_receipt_for_http(method, url, response)
        else {
            return;
        };
        self.origins
            .insert(receipt.id.clone(), receipt.origin.clone());
        self.store
            .tab_mut(&self.tab_key)
            .receive_request(receipt.row, receipt.data);
        self.orbit_page_changed(&response.url, cx);
        self.request_missing_details(cx);
        cx.notify();
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens;
        cx.notify();
    }

    /// The project's root: a source link only opens files inside it.
    pub fn set_project_root(&mut self, root: Option<PathBuf>, cx: &mut Context<'_, Self>) {
        if self.project_root != root {
            self.project_root = root;
            cx.notify();
        }
    }

    /// Whether the bar has anything to show.
    pub fn is_visible(&self) -> bool {
        self.store
            .tab(&self.tab_key)
            .is_some_and(|tab| !tab.is_empty())
    }

    // ─── Data intake ────────────────────────────────────────────────────────

    /// A response read natively by the browser: a document or a fetch/XHR.
    pub fn on_response(&mut self, response: ToolbarResponse, cx: &mut Context<'_, Self>) {
        let payload = feed::payload_from_response(
            response.full.as_deref(),
            response.summary.as_deref(),
            &response.method,
            &response.url,
        );
        let kind = if response.document {
            ResponseKind::Document
        } else {
            ResponseKind::Fetch
        };
        let messages = self.feed.response(kind, &response.url, payload);
        self.apply(messages, cx);
    }

    /// The main frame started loading a new document: the old page's bar goes now, so it never
    /// shows over a page it does not describe, and its pending details replies stop counting.
    pub fn on_load_start(&mut self, cx: &mut Context<'_, Self>) {
        self.navigation = self.navigation.wrapping_add(1);
        self.feed.new_document();
        self.store.forget(&self.tab_key);
        self.details_requested.clear();
        self.page_origin = None;
        self.close_panel();
        cx.notify();
    }

    /// The page's own data on DOMContentLoaded, or that it has none.
    pub fn on_page_data(
        &mut self,
        data: Option<ToolbarData>,
        url: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.orbit_page_changed(url, cx);
        self.page_origin = conn_web_toolbar::headers::http_origin(url);
        let messages = match data {
            Some(data) => self.feed.page_data(data),
            None => self.feed.page_ready(url),
        };
        self.apply(messages, cx);
    }

    /// A `laravel-toolbar:update` event of the page.
    pub fn on_page_update(&mut self, data: ToolbarData, cx: &mut Context<'_, Self>) {
        self.apply(vec![ToolbarFeed::page_update(data)], cx);
    }

    /// The payload of a request, from the in-page details fetch. Taken only for a request the
    /// current document asked about and still lists; a late reply for an earlier page, or one
    /// nobody asked for, is dropped.
    pub fn on_details(&mut self, id: &str, raw: ToolbarData, cx: &mut Context<'_, Self>) {
        if !self.details_requested.contains(id)
            || raw
                .get("request_id")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|found| found != id)
        {
            return;
        }
        let Some(tab) = self.store.tab(&self.tab_key) else {
            return;
        };
        if !tab.history.iter().any(|entry| entry.row.id == id) {
            return;
        }
        self.store.tab_mut(&self.tab_key).receive_details(id, raw);
        cx.notify();
    }

    fn apply(&mut self, messages: Vec<ToolbarMessage>, cx: &mut Context<'_, Self>) {
        for message in messages {
            let cleared = matches!(message, ToolbarMessage::None);
            feed::apply_message(&mut self.store, &self.tab_key, message);
            if cleared {
                self.details_requested.clear();
                self.close_panel();
            }
        }
        self.request_missing_details(cx);
        cx.notify();
    }

    /// A summary has a row only: the page's `/_toolbar/requests/{id}` has the payload.
    fn request_missing_details(&mut self, cx: &mut Context<'_, Self>) {
        let Some(tab) = self.store.tab(&self.tab_key) else {
            return;
        };
        let Some(id) = tab.shown_id().map(ToOwned::to_owned) else {
            return;
        };
        if tab.shown_data().is_some() || !self.details_requested.insert(id.clone()) {
            return;
        }
        // A request an API response reported loads from the app that served it; a page's loads
        // in the page, with its cookies.
        if let Some(origin) = self.origins.get(&id).cloned() {
            let Some(request) = conn_web_toolbar::headers::toolbar_details_request(&origin, &id)
            else {
                return;
            };
            let navigation = self.navigation;
            let task = conn_ui::RT.spawn(async move { conn_api_client::send(&request).await });
            cx.spawn(async move |this, cx| {
                if let Some(raw) = task.await.ok().and_then(|response| {
                    conn_web_toolbar::headers::parse_toolbar_details(&origin, &id, &response)
                }) {
                    let _ = this.update(cx, |this, cx| {
                        if this.navigation == navigation {
                            this.on_details(&id, raw, cx);
                        }
                    });
                }
            })
            .detach();
        } else if let Some(origin) = self.page_origin.as_deref()
            && let Some(view) = self.view.borrow().as_ref()
        {
            view.execute_javascript(&details_script(&id, origin));
        }
    }

    /// Picks a request in the Requests panel and loads its details.
    pub fn select_request(&mut self, id: &str, cx: &mut Context<'_, Self>) {
        self.store.tab_mut(&self.tab_key).select(Some(id));
        // A request the page cannot be asked about again has no details to fetch.
        self.request_missing_details(cx);
        cx.notify();
    }

    // ─── Panels ─────────────────────────────────────────────────────────────

    pub fn active(&self) -> Option<PanelId> {
        self.hovered.or(self.pinned)
    }

    fn close_panel(&mut self) {
        self.pinned = None;
        self.hovered = None;
        self.hover_task = None;
    }

    fn enter(&mut self, id: PanelId, cx: &mut Context<'_, Self>) {
        self.hover_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(OPEN_DELAY).await;
            this.update(cx, |this, cx| {
                this.hovered = Some(id);
                cx.notify();
            })
            .ok();
        }));
    }

    fn leave(&mut self, cx: &mut Context<'_, Self>) {
        self.hover_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CLOSE_DELAY).await;
            this.update(cx, |this, cx| {
                this.hovered = None;
                cx.notify();
            })
            .ok();
        }));
    }

    fn stay(&mut self) {
        self.hover_task = None;
    }

    /// `pin`: a resize starts: the open panel stays.
    fn pin(&mut self) {
        self.hover_task = None;
        self.pinned = self.hovered.or(self.pinned);
        self.hovered = None;
    }

    fn toggle(&mut self, id: PanelId, cx: &mut Context<'_, Self>) {
        self.hover_task = None;
        self.hovered = None;
        self.pinned = if self.pinned == Some(id) {
            None
        } else {
            Some(id)
        };
        cx.notify();
    }

    /// Gives the flyout all the height it can have, without saving it as the user's choice.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fill_page_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.resize.drag_to(self.resize.available);
        cx.notify();
    }

    /// Keeps the height the user chooses in `path`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn save_height_in_for_test(&mut self, path: PathBuf) {
        self.height_path = path;
    }

    /// The panel a click keeps open.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pinned_for_test(&self) -> Option<PanelId> {
        self.pinned
    }

    // ─── Flyout resize ──────────────────────────────────────────────────────

    /// The flyout's distance from the page's edges, and from the bar's own.
    const fn sheet_insets(&self) -> (f32, f32) {
        if self.docked {
            // The bar has the same inset above its containers.
            (chrome::BAR_INSET_PX, 0.0)
        } else {
            (TOOLBAR_SHEET_INSET, TOOLBAR_SHEET_INSET)
        }
    }

    fn sync_available(&mut self) {
        let page = self.page_bounds.get().map_or(0.0, |bounds| bounds.height);
        let (edge, bar) = self.sheet_insets();
        let available = (page - edge - bar).floor().max(0.0);
        if available > 0.0 {
            self.resize.available = available;
        }
    }

    fn begin_drag(&mut self, y: f32, cx: &mut Context<'_, Self>) {
        self.pin();
        self.drag = Some((y, self.resize.height()));
        cx.notify();
    }

    fn drag_to(&mut self, y: f32, cx: &mut Context<'_, Self>) {
        if let Some((from, start)) = self.drag {
            self.resize.drag_to(start + (from - y));
            cx.notify();
        }
    }

    fn end_drag(&mut self, cx: &mut Context<'_, Self>) {
        if self.drag.take().is_some() {
            save_panel_height(&self.height_path, self.resize.preferred);
            cx.notify();
        }
    }

    fn resize_key(&mut self, key: &str, shift: bool, cx: &mut Context<'_, Self>) -> bool {
        self.pin();
        let handled = self.resize.key(key, shift).is_some();
        if handled {
            save_panel_height(&self.height_path, self.resize.preferred);
            cx.notify();
        }
        handled
    }

    // ─── Actions ────────────────────────────────────────────────────────────

    /// Asks the app to open `file[:line]` in its Files panel, only for a file inside the project
    /// root. The root may be on another machine (an Orbit container), so this checks the path as
    /// text; the thread's server resolves it and refuses a link that leaves the workspace.
    pub fn open_source(&mut self, target: &str, cx: &mut Context<'_, Self>) {
        if let Some((file, line)) = self
            .project_root_str()
            .and_then(|root| source_target(root, target))
        {
            cx.emit(WebToolbarEvent::OpenSource { file, line });
        }
    }

    /// "Open in Database": the query goes to the Database panel with its bindings inlined.
    pub fn open_query(&mut self, sql: String, cx: &mut Context<'_, Self>) {
        cx.emit(WebToolbarEvent::OpenQuery(sql));
    }

    /// Whether source links can open: the bar knows the project's root.
    pub fn can_open_source(&self) -> bool {
        self.project_root_str().is_some()
    }

    /// The `file:line` target of a source link, or `None` when it cannot open (no project root, or
    /// a file outside it).
    pub fn source_link_target(&self, file: &str, line: Option<u32>) -> Option<String> {
        let root = self.project_root_str()?;
        workspace_path(root, file)?;
        Some(match line {
            Some(line) => format!("{file}:{line}"),
            None => file.to_owned(),
        })
    }

    fn project_root_str(&self) -> Option<&str> {
        self.project_root
            .as_deref()
            .and_then(Path::to_str)
            .filter(|root| !root.trim().is_empty())
    }

    // ─── Render ─────────────────────────────────────────────────────────────

    /// A container of bar items.
    fn bar_group(&self) -> gpui_kit::Div {
        if self.docked {
            chrome::bar_group(&self.tokens)
        } else {
            chrome::toolbar_group(&self.tokens)
        }
    }

    /// A bar item: flat inside its group, a light fill on hover, a stronger one while open.
    fn bar_item(
        &self,
        id: PanelId,
        label: &str,
        children: Vec<gpui_kit::AnyElement>,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let active = self.active() == Some(id);
        let fg = to_hsla(self.tokens.foreground);
        let element_id = gpui_kit::SharedString::from(format!("laravel-toolbar-item-{}", id.key()));
        let item = if self.docked {
            let state = if active {
                chrome::BarButtonState::Open
            } else {
                chrome::BarButtonState::Idle
            };
            let item = chrome::bar_button(element_id, &self.tokens, state)
                .line_height(px(chrome::XS_LINE_HEIGHT_PX));
            // Orbit has only its mark, in the middle of a square.
            if id == PanelId::Orbit {
                item
            } else {
                item.px(px(8.0))
            }
        } else {
            let hover = hsla_alpha(self.tokens.foreground, 0.06);
            let pressed = hsla_alpha(self.tokens.foreground, 0.10);
            h_flex()
                .id(element_id)
                .h(px(24.0))
                .flex_shrink_0()
                .items_center()
                .pl(px(if id == PanelId::Request { 4.0 } else { 8.0 }))
                .pr(px(8.0))
                .rounded_full()
                .cursor_pointer()
                .font_weight(FontWeight::MEDIUM)
                .hover(move |s| s.bg(hover))
                .when(active, |item| item.bg(pressed))
        };
        item.test_support()
            .a11y_button(
                format!("browser.laravel-toolbar.item.{}", id.key()),
                label.to_owned(),
            )
            .gap(px(4.0))
            .text_size(px(TEXT_PX))
            .text_color(fg)
            // The route gives way before anything else.
            .when(id == PanelId::Request, |item| item.min_w_0().flex_shrink(1.0))
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.enter(id, cx);
                } else {
                    this.leave(cx);
                }
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                this.toggle(id, cx);
            }))
            .children(children)
            .into_any_element()
    }

    fn bar_icon(&self, concept: &'static str) -> gpui_kit::AnyElement {
        icons::concept(concept, 14.0, to_hsla(self.tokens.muted_foreground)).into_any_element()
    }

    fn bar_text(
        &self,
        text: impl Into<gpui_kit::SharedString>,
        muted: bool,
    ) -> gpui_kit::AnyElement {
        let color = if muted {
            to_hsla(self.tokens.muted_foreground)
        } else {
            to_hsla(self.tokens.foreground)
        };
        div()
            .truncate()
            .text_color(color)
            .child(text.into())
            .into_any_element()
    }

    /// An item's icon, with a dot while what is behind it needs a look.
    fn bar_mark(&self, icon: gpui_kit::AnyElement, warned: bool) -> gpui_kit::AnyElement {
        div()
            .relative()
            .child(icon)
            .children(warned.then(|| {
                div()
                    .absolute()
                    .top(px(-2.0))
                    .right(px(-2.0))
                    .size(px(6.0))
                    .rounded_full()
                    .bg(to_hsla(self.tokens.warning))
            }))
            .into_any_element()
    }

    /// The bar, laid out for the width it gets: which parts it has depends on that.
    fn render_bar(&self, cx: &mut Context<'_, Self>) -> impl IntoElement + use<> {
        let toolbar = cx.entity();
        let last_width = self.bar_width.clone();
        canvas(
            move |bounds, window, cx| {
                let width = f32::from(bounds.size.width);
                // An open panel chose its columns by the width before this one.
                if last_width.replace(width) != width && toolbar.read(cx).active().is_some() {
                    let toolbar = toolbar.downgrade();
                    cx.defer(move |cx| {
                        let _ = toolbar.update(cx, |_, cx| cx.notify());
                    });
                }
                let mut bar = Self::fit_bar(&toolbar, width, window, cx);
                bar.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                bar
            },
            |_, mut bar, window, cx| bar.paint(window, cx),
        )
        .size_full()
    }

    /// The bar with as many metrics as fit in `width`. They leave whole, the last one first; an
    /// undocked bar keeps them all.
    fn fit_bar(
        toolbar: &Entity<Self>,
        width: f32,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) -> gpui_kit::AnyElement {
        let route_width = {
            let characters = if width < SHORT_ROUTE_WIDTH {
                12.0
            } else {
                18.0
            };
            let text = window.text_system();
            let font = text.resolve_font(&window.text_style().font());
            text.ch_advance(font, px(TEXT_PX))
                .map_or(px(TEXT_PX * characters), |ch| ch * characters)
        };
        let mut metrics = METRIC_COUNT;
        loop {
            let mut bar =
                toolbar.update(cx, |this, cx| this.bar_row(width, metrics, route_width, cx));
            if metrics == 0 || !toolbar.read(cx).docked {
                return bar;
            }
            let natural = bar.layout_as_root(
                gpui_kit::size(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
                window,
                cx,
            );
            if f32::from(natural.width) <= width {
                return bar;
            }
            metrics -= 1;
        }
    }

    /// The bar's row for `width`, with its first `metrics` metrics.
    fn bar_row(
        &self,
        width: f32,
        metrics: usize,
        route_width: Pixels,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let tokens = &self.tokens;
        let tab = self.store.tab(&self.tab_key);
        let selected = tab.and_then(|tab| tab.shown_data());
        let history_len = tab.map_or(0, |tab| tab.history.len());
        let summary = tab.and_then(|tab| {
            let row = tab.shown_row()?;
            Some(summarize(row, selected))
        });

        let mut left = self
            .bar_group()
            .min_w_0()
            .when(self.docked, |group| group.flex_auto().overflow_hidden());
        left = left.child(self.bar_item(
            PanelId::Requests,
            "Requests on this page",
            vec![
                self.bar_icon("superhero/list.svg"),
                self.bar_text(format_count(history_len as f64), false),
            ],
            cx,
        ));
        if let Some(summary) = &summary {
            let route = self.bar_text(
                summary
                    .route_name
                    .clone()
                    .unwrap_or_else(|| "Unnamed route".to_owned()),
                true,
            );
            left = left.child(self.bar_item(
                PanelId::Request,
                "Request details",
                vec![
                        parts::status_badge(tokens, summary.status),
                        parts::method_badge(tokens, &summary.method),
                        div()
                            .min_w_0()
                            .when(self.docked, |route| route.max_w(route_width))
                            .child(route)
                            .into_any_element(),
                    ],
                cx,
            ));
        }

        let row = if self.docked {
            chrome::bar(tokens, chrome::BarEdge::Bottom)
        } else {
            h_flex()
                .w_full()
                .items_center()
                .gap(px(8.0))
                .px(px(6.0))
                .py(px(7.5))
                .border_t_1()
                .border_color(to_hsla(tokens.shell_divider))
        };
        let mut row = row
            .id("laravel-toolbar-bar")
            .test_support()
            .a11y_group("browser.laravel-toolbar.bar", "Laravel toolbar")
            .overflow_hidden()
            .child(left);

        if let Some(data) = selected
            && metrics > 0
        {
            row = row.child(
                self.bar_group()
                    .children(self.metric_items(data, metrics, cx)),
            );
        }

        let mut right = h_flex()
            .ml_auto()
            .flex_shrink_0()
            .items_center()
            .gap(px(if self.docked {
                chrome::BAR_INSET_PX
            } else {
                8.0
            }));
        let mut has_right = false;
        // The idle entry shows for any page Orbit could serve; nothing is asked until the user
        // loads controls from its panel.
        if self.orbit.is_eligible() {
            has_right = true;
            let icon = self.bar_mark(orbit::orbit_icon(tokens), self.orbit.has_warnings());
            right = right.child(self.bar_group().child(self.bar_item(
                PanelId::Orbit,
                "Orbit",
                vec![icon],
                cx,
            )));
        }
        if let (Some(data), true) = (selected, width >= WIDTH_2XL) {
            has_right = true;
            right = right.child(self.bar_group().child(self.environment_item(data, cx)));
        }
        row.when(has_right, |row| row.child(right))
            .into_any_element()
    }

    /// The first `count` metrics of a request.
    fn metric_items(
        &self,
        data: &ToolbarData,
        count: usize,
        cx: &mut Context<'_, Self>,
    ) -> Vec<gpui_kit::AnyElement> {
        let memory = model::str_at(
            data,
            &["profiler", "total_allocated_memory", "formattedValue"],
        )
        .unwrap_or("–")
        .to_owned();
        let queries = model::at(data, &["queries", "queries"])
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len);
        let metrics: [_; METRIC_COUNT] = [
            (
                PanelId::Timings,
                "Timings",
                self.bar_icon("superhero/timer.svg"),
                format_ms(model::wall_time_ms(data)),
            ),
            (
                PanelId::Memory,
                "Memory",
                self.bar_icon("superhero/memory.svg"),
                memory,
            ),
            (
                PanelId::Database,
                "Database queries",
                self.bar_mark(
                    self.bar_icon("superhero/database.svg"),
                    has_query_issues(data),
                ),
                format_count(queries as f64),
            ),
            (
                PanelId::Models,
                "Eloquent models",
                self.bar_icon("superhero/package.svg"),
                format_count(model_count(data) as f64),
            ),
        ];
        metrics
            .into_iter()
            .take(count)
            .map(|(id, label, icon, value)| {
                self.bar_item(id, label, vec![icon, self.bar_text(value, false)], cx)
            })
            .collect()
    }

    /// The versions of the framework and PHP.
    fn environment_item(
        &self,
        data: &ToolbarData,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let tokens = &self.tokens;
        let app = model::framework(Some(data));
        let php_version = model::str_at(data, &["php", "version"]);
        let short = |version: Option<&str>| {
            version.map_or_else(
                || "–".to_owned(),
                |v| v.split('.').take(2).collect::<Vec<_>>().join("."),
            )
        };
        let mut content = Vec::new();
        if app.name == "Symfony" {
            content.push(parts::brand_icon(tokens, parts::Brand::Symfony));
        } else if app.is_laravel {
            content.push(parts::brand_icon(tokens, parts::Brand::Laravel));
        }
        content.push(self.bar_text(short(app.version.as_deref()), true));
        content.push(self.bar_text("·", true));
        content.push(parts::brand_icon(tokens, parts::Brand::Php));
        content.push(self.bar_text(short(php_version), true));
        self.bar_item(
            PanelId::Environment,
            &format!("{} and PHP", app.name),
            content,
            cx,
        )
    }

    /// The floating sheet over the page, inset like the bar's groups.
    fn render_sheet(
        &mut self,
        id: PanelId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let tokens = self.tokens.clone();
        let height = self.resize.height();
        let body = match id {
            PanelId::Requests => self.render_requests_panel(window, cx),
            PanelId::Request => self.render_request_panel(window, cx),
            PanelId::Timings => self.render_timings_panel(window, cx),
            PanelId::Memory => self.render_memory_panel(window, cx),
            PanelId::Database => self.render_database_panel(window, cx),
            PanelId::Models => self.render_models_panel(window, cx),
            PanelId::Orbit => self.render_orbit_panel(window, cx),
            PanelId::Environment => self.render_environment_panel(window, cx),
        };
        let docked = self.docked;
        let (inset, bar_inset) = self.sheet_insets();
        let sheet = div()
            .id("laravel-toolbar-sheet")
            .test_support()
            .a11y_group(
                format!("browser.laravel-toolbar.panel.{}", id.key()),
                format!("{} panel", id.key()),
            )
            .occlude()
            .absolute()
            .left(px(inset))
            .right(px(inset))
            .bottom(px(bar_inset))
            .h(px(height))
            .overflow_hidden()
            .rounded(px(12.0))
            .border_1()
            .border_color(to_hsla(tokens.shell_divider_header))
            .bg(to_hsla(conn_ui::chrome::card_solid_fill(&tokens)))
            .text_color(to_hsla(tokens.foreground))
            .shadow_lg()
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.stay();
                } else if docked || this.pinned.is_none() {
                    // Docked, a pinned panel comes back from under the one hovered over it.
                    this.leave(cx);
                }
            }))
            .child(body)
            .child(conn_ui::overlay::sheet_guard());
        // The sheet's band reaches from the page's top edge to the bar; the page behind stays
        // visible around the sheet.
        deferred(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom(relative(1.0))
                .h(px(height + inset + bar_inset))
                .child(sheet),
        )
        .with_priority(chrome::SHEET_LAYER_PRIORITY)
        .into_any_element()
    }

    /// While a resize drag runs, window-level capture listeners follow the pointer over any surface
    /// and end the drag on release: the press on the header owns the gesture, whatever lies under
    /// the pointer since. The transparent layer over the window only shows the cursor.
    fn render_drag_layer(&self, cx: &mut Context<'_, Self>) -> Option<gpui_kit::AnyElement> {
        self.drag?;
        let bar = cx.entity().downgrade();
        let gesture = canvas(
            |_, _, _| {},
            move |_, (), window, _| {
                let moved = bar.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let _ = moved.update(cx, |bar, cx| {
                        if event.pressed_button == Some(MouseButton::Left) {
                            bar.drag_to(f32::from(event.position.y), cx);
                        } else {
                            // The button went up while the bar was not drawn.
                            bar.end_drag(cx);
                        }
                    });
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        let _ = bar.update(cx, |bar, cx| bar.end_drag(cx));
                    }
                });
            },
        );
        Some(
            deferred(
                div()
                    .id("laravel-toolbar-drag")
                    .absolute()
                    .top(px(-4000.0))
                    .left(px(-4000.0))
                    .w(px(9000.0))
                    .h(px(9000.0))
                    .cursor_row_resize()
                    .child(gesture),
            )
            .with_priority(chrome::SHEET_LAYER_PRIORITY + 1)
            .into_any_element(),
        )
    }

    /// The panel's header row, which is also the resize handle (`PanelShell`).
    pub fn panel_header(
        &self,
        icon: &'static str,
        title: String,
        meta: Option<gpui_kit::AnyElement>,
        actions: Option<gpui_kit::AnyElement>,
        has_tabs: bool,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let glyph =
            icons::concept(icon, 14.0, to_hsla(self.tokens.muted_foreground)).into_any_element();
        self.panel_header_with_icon(glyph, title, meta, actions, has_tabs, cx)
    }

    /// The header with any mark in front of the title (the Orbit tool draws its own).
    pub fn panel_header_with_icon(
        &self,
        icon: gpui_kit::AnyElement,
        title: String,
        meta: Option<gpui_kit::AnyElement>,
        actions: Option<gpui_kit::AnyElement>,
        has_tabs: bool,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let tokens = &self.tokens;
        let height = self.resize.height();
        let focus_ring = to_hsla(tokens.ring);
        let mut header = h_flex()
            .id("laravel-toolbar-panel-header")
            .relative()
            .h(px(44.0))
            .flex_shrink_0()
            .items_center()
            .gap(px(12.0))
            .pl(px(12.0))
            .pr(px(6.0))
            .cursor_row_resize()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                    this.begin_drag(f32::from(event.position.y), cx);
                }),
            )
            .child(
                div()
                    .id("laravel-toolbar-resize")
                    .test_support()
                    .a11y(
                        gpui_kit::Role::Splitter,
                        "browser.laravel-toolbar.resize",
                        format!("Resize toolbar panel, {} px", height.round()),
                    )
                    .absolute()
                    .left_0()
                    .right_0()
                    .top_0()
                    .h(px(4.0))
                    .focus_visible(move |s| s.bg(focus_ring))
                    .on_key_down(cx.listener(
                        |this, event: &gpui_kit::KeyDownEvent, _window, cx| {
                            let key = event.keystroke.key.as_str();
                            if this.resize_key(key, event.keystroke.modifiers.shift, cx) {
                                cx.stop_propagation();
                            }
                        },
                    )),
            )
            .child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon)
                    .child(
                        div()
                            .truncate()
                            .text_size(px(TEXT_PX))
                            .font_weight(FontWeight::MEDIUM)
                            .child(title),
                    ),
            );
        if let Some(meta) = meta {
            header = header.child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(TEXT_PX))
                    .text_color(to_hsla(tokens.muted_foreground))
                    .child(meta),
            );
        }
        if let Some(actions) = actions {
            header = header.child(
                h_flex()
                    .ml_auto()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(8.0))
                    .child(actions),
            );
        }
        if !has_tabs {
            header = header.border_b_1().border_color(to_hsla(tokens.border));
        }
        header.into_any_element()
    }

    /// `PanelShell`: the header over a body that scrolls (`flush` lays itself out).
    pub fn panel_shell(
        &self,
        panel: PanelId,
        header: gpui_kit::AnyElement,
        flush: bool,
        body: gpui_kit::AnyElement,
    ) -> gpui_kit::AnyElement {
        let scroller = if flush {
            div()
                .id(gpui_kit::SharedString::from(format!(
                    "laravel-toolbar-flush-{}",
                    panel.key()
                )))
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(body)
        } else {
            div()
                .id(gpui_kit::SharedString::from(format!(
                    "laravel-toolbar-scroll-{}",
                    panel.key()
                )))
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(div().flex().flex_col().min_h(px(0.0)).child(body))
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(header)
            .child(scroller)
            .into_any_element()
    }

    /// The search field of the Requests panel, once opened.
    pub fn ensure_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<InputState> {
        if let Some(search) = &self.search {
            return search.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search URL or component"));
        let subscription = cx.subscribe_in(
            &input,
            window,
            |_this, _input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        );
        self._subscriptions.push(subscription);
        // The bar is reused until it is notified: the field's caret and selection change with it.
        self._subscriptions
            .push(cx.observe(&input, |_, _, cx| cx.notify()));
        self.search = Some(input.clone());
        input
    }
}

impl Render for WebToolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.renders_for_test += 1;
        }
        self.sync_available();
        let corners = self.frame_corners.clone();
        let fill = to_hsla(conn_ui::chrome::card_solid_fill(&self.tokens));
        let background = canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                let bottom = corners(bounds);
                window.paint_quad(gpui_kit::fill(bounds, fill).corner_radii(Corners {
                    bottom_left: bottom.bottom_left,
                    bottom_right: bottom.bottom_right,
                    ..Default::default()
                }));
            },
        )
        .absolute()
        .inset_0();
        let bar = self.render_bar(cx);
        let sheet = if self.is_visible() {
            self.active().map(|id| self.render_sheet(id, window, cx))
        } else {
            None
        };
        let drag = self.render_drag_layer(cx);
        div()
            .relative()
            .flex_shrink_0()
            .w_full()
            .h(px(self.height()))
            .child(background)
            .child(bar)
            .children(sheet)
            .children(drag)
    }
}

/// The script that asks the page for a request's payload (`/_toolbar/requests/{id}`) and
/// reports it through the console bridge. A same-origin fetch, so the session cookie applies,
/// and only on the page that reported the request: it does nothing when the document in the view
/// is now on another origin, refuses redirects, and drops an answer from anywhere else.
fn details_script(id: &str, origin: &str) -> String {
    let path = serde_json::to_string(&feed::details_path(id)).unwrap_or_default();
    let id = serde_json::to_string(id).unwrap_or_default();
    let origin = serde_json::to_string(origin).unwrap_or_default();
    format!(
        r#"(()=>{{const o={origin};if(location.origin!==o)return;fetch({path},{{credentials:"same-origin",mode:"same-origin",redirect:"error",headers:{{Accept:"application/json"}}}}).then(r=>r.ok&&new URL(r.url).origin===o?r.json():null).then(j=>{{if(j&&j.raw&&location.origin===o)console.debug("{prefix}"+JSON.stringify({{type:"laravelToolbarDetails",id:{id},raw:j.raw}}));}}).catch(()=>{{}});}})();"#,
        prefix = RPC_PREFIX
    )
}

/// The console prefix the browser panel listens for.
pub const RPC_PREFIX: &str = "__CONN_OVERLAY_RPC__:";

/// The script run at the start and end of every load: the host flag and the CSS that hides the
/// page's own bar while the client draws it.
pub fn host_script() -> String {
    let css = serde_json::to_string(HIDE_PAGE_TOOLBAR_CSS).unwrap_or_default();
    format!(
        r#"(()=>{{try{{window.__LARAVEL_TOOLBAR_HOST__={host};if(!document.getElementById("conn-laravel-toolbar-hide")){{const s=document.createElement("style");s.id="conn-laravel-toolbar-hide";s.textContent={css};(document.head||document.documentElement).appendChild(s);}}}}catch(e){{}}}})();"#,
        host = serde_json::to_string(TOOLBAR_HOST_NAME).unwrap_or_default()
    )
}

/// `file[:line]` as a path relative to `root` and a one-based line, or `None` for a file outside
/// `root`.
fn source_target(root: &str, target: &str) -> Option<(String, Option<usize>)> {
    let (file, line) = split_location(target);
    Some((workspace_path(root, file)?, line.filter(|&line| line > 0)))
}

/// `file` relative to `root`. An absolute `file` must sit under `root`; a relative one is already
/// relative to it. Empty, `.` and `..` parts, backslashes and NULs are refused, so the path never
/// leaves `root`. This works on the text alone: `root` may be a folder on another machine.
fn workspace_path(root: &str, file: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    let relative = if file.starts_with('/') {
        file.strip_prefix(root)?.strip_prefix('/')?
    } else {
        let mut rest = file;
        while let Some(stripped) = rest.strip_prefix("./") {
            rest = stripped;
        }
        rest
    };
    let safe = !relative.is_empty()
        && !relative.starts_with('~')
        && !relative.contains(['\0', '\\'])
        && relative
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."));
    safe.then(|| relative.to_owned())
}

/// `path/to/file.php:42` as a file and a line.
fn split_location(target: &str) -> (&str, Option<usize>) {
    match target.rsplit_once(':') {
        Some((file, line)) if line.chars().all(|c| c.is_ascii_digit()) && !line.is_empty() => {
            (file, line.parse().ok())
        }
        _ => (target, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_location_into_file_and_line() {
        assert_eq!(
            split_location("app/Http/X.php:42"),
            ("app/Http/X.php", Some(42))
        );
        assert_eq!(split_location("app/Http/X.php"), ("app/Http/X.php", None));
        assert_eq!(split_location("C:foo"), ("C:foo", None));
        assert_eq!(split_location("a.php:"), ("a.php:", None));
        assert_eq!(split_location("a:b.php:7"), ("a:b.php", Some(7)));
        assert_eq!(split_location("a.php:x7"), ("a.php:x7", None));
    }

    #[test]
    fn an_absolute_path_under_the_root_becomes_relative() {
        for root in ["/srv/app", "/srv/app/"] {
            assert_eq!(
                workspace_path(root, "/srv/app/app/Http/X.php").as_deref(),
                Some("app/Http/X.php"),
                "{root}"
            );
        }
        assert_eq!(
            source_target("/srv/app", "/srv/app/routes/web.php:12"),
            Some(("routes/web.php".to_owned(), Some(12)))
        );
    }

    #[test]
    fn a_relative_path_stays_relative() {
        assert_eq!(
            source_target("/srv/app", "app/Models/User.php:3"),
            Some(("app/Models/User.php".to_owned(), Some(3)))
        );
        assert_eq!(
            workspace_path("/srv/app", "./resources/js/Pages/Home.vue").as_deref(),
            Some("resources/js/Pages/Home.vue")
        );
        assert_eq!(
            source_target("/srv/app", "a.php:0"),
            Some(("a.php".to_owned(), None)),
            "line 0 is no line"
        );
    }

    #[test]
    fn a_file_outside_the_project_does_not_open() {
        let root = "/srv/app";
        for target in [
            "/etc/hosts:1",
            "/srv/application/x.php",
            "/srv/app",
            "/srv/app/",
            "/srv/app/../secret.php",
            "/srv/app/a/../../secret.php",
            "../../etc/hosts",
            "a/../../b.php",
            "a//b.php",
            "./",
            "",
            "~/x.php",
            "a\\..\\b.php",
            "a\0b.php",
        ] {
            assert_eq!(source_target(root, target), None, "{target:?}");
        }
    }

    #[test]
    fn the_details_script_fetches_the_request_path() {
        let script = details_script("a b/1", "http://laravel-app.test");
        assert!(script.contains("/_toolbar/requests/a%20b%2F1"));
        assert!(script.contains("laravelToolbarDetails"));
    }

    #[test]
    fn the_details_script_stays_on_the_pages_origin() {
        let script = details_script("1a00000000000005", "http://laravel-app.test");
        // A path, never a URL of its own: the page's origin serves it.
        assert!(script.contains(r#"fetch("/_toolbar/requests/1a00000000000005""#));
        assert!(
            script.contains(r#"const o="http://laravel-app.test";if(location.origin!==o)return;"#)
        );
        assert!(script.contains(r#"mode:"same-origin""#));
        assert!(script.contains(r#"redirect:"error""#));
        assert!(script.contains("new URL(r.url).origin===o"));
        // A quote in the origin or id cannot break out of the string.
        let hostile = details_script("x\"+alert(1)+\"", "http://a.test\";alert(1);//");
        assert!(hostile.contains(r#"const o="http://a.test\";alert(1);//";"#));
        assert!(hostile.contains(r#"id:"x\"+alert(1)+\"""#));
    }

    #[test]
    fn the_host_script_names_the_host_and_hides_the_page_bar() {
        let script = host_script();
        assert!(script.contains("__LARAVEL_TOOLBAR_HOST__=\"Conn\""));
        assert!(script.contains("laravel-toolbar-shadow-host"));
    }
}
