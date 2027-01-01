//! A group of panels that belongs to no thread, in a window of its own.
//!
//! [`PanelGroups`] holds every group and is the one truth about them: a window draws its group from
//! there and changes it only there, and the app saves it. A [`PanelWindow`] owns the pages of its
//! panels. Nothing here knows which thread the main window shows, so no page can borrow it: a page
//! has no thread, project, folder or environment, and gets the General scopes.
//!
//! What only the app can do for a page goes out as a [`PanelWindowEvent`]. What an update carries
//! over is in [`handover`].

mod handover;

pub(crate) use self::handover::WindowBusy;

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use conn_client::Connection;
use conn_panel_browser::panel_session::PanelSessions;
use conn_state::thread_tabs::{Destination, TabId};
use conn_state::{
    PanelRefused, RightPanelTab, WindowGroup, WindowGroupId, WindowGroups, WindowPanel,
    WindowPanelId,
};
use conn_theme::Tokens;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::h_flex;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Corners, Entity, EventEmitter, FocusHandle, Pixels, Point,
    SharedString, Window, div, px,
};
use tokio::sync::oneshot;

use super::addons::{self, PanelAddon};
use super::browser::{BrowserPanel, BrowserTabEvent, Navigation};
#[cfg(feature = "panel-database")]
use super::database::{DatabasePanel, DatabaseWork};
use super::device::{self, DeviceFleet, DevicePanel, DeviceView};
use super::header::{
    AddMenu, PanelMenuItem, StripLook, StripTab, TabBarScroll, TabStrip, TabStripCallbacks,
    panel_tab_icon_path, render_add_button, render_add_menu, render_tab_strip,
};
use super::pull_request_open::{
    AskedPage, Opened, PullRequestCall, PullRequestError, PullRequestFailure, PullRequestOpens,
    PullRequestTarget,
};
use super::tab_menu::{MenuPlace, TabMenuItem, render_tab_menu};
use super::web_host_bridge::HostPanelAction;
use super::web_panel::{
    HostActionAnswer, HostActionFailure, TOOL_CALL_TIMEOUT, ToolCallContextScope, WebPanelContext,
    WebPanelEvent, WebPanelHost,
};
#[cfg(feature = "panel-web-toolbar")]
use super::web_toolbar::WebToolbarEvent;
use super::{chrome, is_page_key_of, pages, profile_key, scope_of_key};
use crate::a11y::ConnA11yExt as _;
use crate::app::{FocusBrowserAddress, NewRightPanelSurface};
use crate::shell::{CardClip, outer_shell_fill, window_drag_area};
use crate::theme::hsla;

/// The bar: the tabs' 28px, and 4px over and under them.
pub(crate) const BAR_HEIGHT_PX: f32 = 36.0;
/// Where the first tab starts, clear of the window's buttons.
pub(crate) const FIRST_TAB_PX: f32 = 82.0;
/// The system's window corners are 16px on macOS 27, so a card this far inside them has curves
/// parallel to theirs with [`CARD_CORNER_PX`].
pub(crate) const CARD_INSET_PX: f32 = 2.0;
pub(crate) const CARD_CORNER_PX: f32 = 14.0;
/// What stays bare at the bar's end, to hold the window by.
const BAR_BARE_PX: f32 = 28.0;
const BAR_GAP_PX: f32 = 4.0;
/// While the bar is hidden, what of the window's top still moves it. No panel has a control there.
const HIDDEN_BAR_DRAG_PX: f32 = 4.0;
/// Where the system's close button starts: 14px wide, its centre is 20px and 18px in.
pub(crate) const TRAFFIC_LIGHT_PX: (f32, f32) = (13.0, 11.0);
pub(crate) const MIN_SIZE_PX: (f32, f32) = (360.0, 280.0);

/// The six panels a window's "+" lists first.
fn designed_panels() -> [RightPanelTab; 6] {
    let addon = |id: &str| RightPanelTab::Addon(id.to_owned());
    [
        addon(addons::MISSION_CONTROL_ADDON_ID),
        RightPanelTab::Browser,
        RightPanelTab::Database,
        addon(addons::MCP_ADDON_ID),
        addon(addons::API_CLIENT_ADDON_ID),
        RightPanelTab::Device,
    ]
}

/// Whether a panel of `kind` can be opened in a window now, from a menu or by an agent. A window has
/// no project, and a web panel needs its registration, though not its page.
#[must_use]
pub(crate) fn offered_in_window(kind: &RightPanelTab, addons: &[PanelAddon]) -> bool {
    conn_state::opens_in_window(kind)
        && super::is_tab_enabled(kind)
        && kind.addon_id().is_none_or(|id| {
            addons.iter().any(|addon| {
                addon.manifest.id == id
                    && !addon.is_hidden()
                    && !addon.is_unregistered()
                    && !addon.manifest.needs_project
            })
        })
}

/// The rows of a window's "+": the six, then the other registered web panels.
#[must_use]
pub(crate) fn window_menu_items(addons: &[PanelAddon]) -> Vec<PanelMenuItem> {
    let six = designed_panels();
    let others = addons
        .iter()
        .map(|addon| RightPanelTab::Addon(addon.manifest.id.clone()))
        .filter(|kind| !six.contains(kind) && offered_in_window(kind, addons))
        .collect::<Vec<_>>();
    six.into_iter()
        .chain(others)
        .map(|tab| PanelMenuItem {
            label: pages::window_panel_name(&tab, addons),
            icon: panel_tab_icon_path(&tab, addons),
            shortcut: tab.menu_shortcut(),
            available: offered_in_window(&tab, addons),
            tab,
        })
        .collect()
}

/// Every panel group of this Mac that belongs to no thread. Its windows and the app observe it.
pub(crate) struct PanelGroups(WindowGroups);

impl PanelGroups {
    pub(crate) fn new(groups: WindowGroups) -> Self {
        Self(groups)
    }

    pub(crate) fn get(&self) -> &WindowGroups {
        &self.0
    }

    /// Changes the groups; everyone who shows or saves them hears of it.
    pub(crate) fn change<R>(
        &mut self,
        cx: &mut Context<'_, Self>,
        change: impl FnOnce(&mut WindowGroups) -> R,
    ) -> R {
        cx.notify();
        change(&mut self.0)
    }
}

/// What every page of every window shares with the app, which hands on each change at once.
#[derive(Clone)]
pub(crate) struct WindowLinks {
    pub(crate) tokens: Tokens,
    /// The registrations of the bound profile.
    pub(crate) addons: Arc<[PanelAddon]>,
    /// The bound profile's scope, which its pages' keys carry (see [`super::page_owner_key`]).
    pub(crate) scope: Option<i64>,
    /// The primary server's.
    pub(crate) connection: Option<Connection>,
    pub(crate) fleet: DeviceFleet,
    pub(crate) orbit_tasks: Arc<crate::orbit_tasks::OrbitTasksRuntime>,
}

/// What a window asks of the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PanelWindowEvent {
    /// A page asked for a new General thread on the orchestrator Node.
    StartOrchestratorThread(String),
    /// A page asked for a task agent's thread: it opens in the main window.
    OpenTaskAgent {
        environment_id: String,
        thread_id: String,
    },
    RefreshVirtualMachines,
    RetryPanelRegistration,
}

enum Page {
    Browser(Entity<BrowserPanel>),
    Web {
        host: Entity<WebPanelHost>,
        /// The pull request asked for last, until it opened.
        pull_request: PullRequestOpens,
    },
    #[cfg(feature = "panel-database")]
    Database(Entity<DatabasePanel>),
    Device(Entity<DevicePanel>),
}

impl Page {
    fn set_visible(&self, visible: bool, cx: &mut App) {
        match self {
            Self::Browser(page) => page.update(cx, |page, cx| page.set_visible(visible, cx)),
            Self::Web { host, .. } => host.update(cx, |host, cx| host.set_visible(visible, cx)),
            #[cfg(feature = "panel-database")]
            Self::Database(_) => {}
            Self::Device(page) => {
                page.update(cx, |page, cx| page.set_view(device_view(visible), cx));
            }
        }
    }

    fn set_tokens(&self, tokens: &Tokens, cx: &mut App) {
        let tokens = tokens.clone();
        match self {
            Self::Browser(page) => page.update(cx, |page, cx| page.set_tokens(tokens, cx)),
            Self::Web { host, .. } => host.update(cx, |host, cx| host.set_tokens(tokens, cx)),
            #[cfg(feature = "panel-database")]
            Self::Database(page) => page.update(cx, |page, cx| page.set_tokens(tokens, cx)),
            Self::Device(page) => page.update(cx, |page, cx| page.set_tokens(tokens, cx)),
        }
    }

    /// What closing the page would lose or cut off.
    fn work(&self, cx: &App) -> Option<&'static str> {
        match self {
            Self::Browser(page) => page.read(cx).has_unsaved_text().then_some(TYPED_TEXT),
            Self::Web { host, .. } => web_work(host.read(cx)),
            #[cfg(feature = "panel-database")]
            Self::Database(page) => page.read(cx).work_in_general(cx).map(database_work),
            Self::Device(_) => None,
        }
    }

    /// Where the page is, for its panel's saved place. `None` when it says nothing new: a page
    /// nobody used is still where the panel left it.
    fn place(&self, cx: &App) -> Option<Option<Destination>> {
        match self {
            Self::Browser(page) => {
                let url = page.read(cx).saved_url();
                Some(Destination::url(&url))
            }
            Self::Web { host, .. } => {
                let route = host.read(cx).own_route()?;
                Some(Destination::route(&route))
            }
            #[cfg(feature = "panel-database")]
            Self::Database(_) => None,
            Self::Device(_) => None,
        }
    }
}

/// What a panel holds that closing it would lose or cut off, as an agent reads it.
pub(crate) const TYPED_TEXT: &str = "it has text that was typed into its page";
pub(crate) const RUNNING_CALL: &str = "a tool call is running in it";

#[cfg(feature = "panel-database")]
pub(crate) fn database_work(work: DatabaseWork) -> &'static str {
    match work {
        DatabaseWork::RunningQuery => "a query is running in it",
        DatabaseWork::OpenForm => "its connection form is open",
        DatabaseWork::UnsavedSql => "it has SQL that is not saved",
    }
}

/// Nobody's Devices: no thread has the screen that is open in it.
fn device_view(shown: bool) -> DeviceView {
    DeviceView {
        owner: None,
        shown,
        uncovered: shown,
    }
}

/// What closing the web page of `host` would lose or cut off.
pub(crate) fn web_work(host: &WebPanelHost) -> Option<&'static str> {
    if host.busy() {
        Some(RUNNING_CALL)
    } else {
        host.has_unsaved_work().then_some(TYPED_TEXT)
    }
}

/// The pages of a profile that is not bound now, and where its panels were.
#[derive(Default)]
struct ParkedProfile {
    pages: HashMap<WindowPanelId, Page>,
    places: HashMap<WindowPanelId, Destination>,
    /// As [`PanelWindow::opened`].
    opened: HashMap<WindowPanelId, String>,
    addons: Option<Arc<[PanelAddon]>>,
}

/// What a page is made from: a profile, and where its panel is there.
struct Making {
    /// What the page's key carries ([`WindowLinks::scope`]).
    scope: Option<i64>,
    addons: Arc<[PanelAddon]>,
    place: Option<Destination>,
    /// The address of a tab the user opened here.
    opened: Option<String>,
}

/// The window of one group.
pub(crate) struct PanelWindow {
    id: WindowGroupId,
    groups: Entity<PanelGroups>,
    links: WindowLinks,
    card_clip: CardClip,
    pages: HashMap<WindowPanelId, Page>,
    parked: HashMap<Option<i64>, ParkedProfile>,
    /// The addresses of browser tabs opened here, until their page is made: the user opened them,
    /// where one a restart left is only restored.
    opened: HashMap<WindowPanelId, String>,
    /// Whether any part of the window is on screen. It is not while it is covered or minimized,
    /// and still is while another window is in front.
    on_screen: bool,
    tab_bar: TabBarScroll,
    add_menu_open: bool,
    tab_menu: Option<(WindowPanelId, Point<Pixels>)>,
    /// Where the open one of the two is, and the "+".
    menu_place: MenuPlace,
    focus: FocusHandle,
    retry_focus: FocusHandle,
    /// In the new copy of an update: the pages of the outgoing app its panels take over.
    carried: Option<handover::Carried>,
    _subscriptions: [gpui_kit::Subscription; 4],
}

impl EventEmitter<PanelWindowEvent> for PanelWindow {}

impl PanelWindow {
    /// The window of group `id`. `opened` is the address of a browser tab it was opened for.
    pub(crate) fn new(
        id: WindowGroupId,
        groups: Entity<PanelGroups>,
        links: WindowLinks,
        opened: HashMap<WindowPanelId, String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let subscriptions = [
            cx.observe(&groups, |this, _, cx| {
                this.sync_visibility(cx);
                cx.notify();
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    let id = this.id.clone();
                    let first = this.groups.read(cx).get().groups().first();
                    if first.is_some_and(|group| *group.id() != id) {
                        this.groups.update(cx, |groups, cx| {
                            groups.change(cx, |groups| groups.mark_used(&id));
                        });
                    }
                }
            }),
            cx.observe_window_bounds(window, |this, window, cx| this.record_bounds(window, cx)),
            cx.observe_window_visibility(window, |this, visibility, _, cx| {
                this.on_screen = visibility.is_visible();
                this.sync_visibility(cx);
            }),
        ];
        // The red button closes the window with all its panels.
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = view.update(cx, |this, cx| this.forget(cx));
            true
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let this = Self {
            id,
            groups,
            links,
            card_clip: CardClip::default(),
            pages: HashMap::new(),
            parked: HashMap::new(),
            opened,
            on_screen: window.is_visible(),
            tab_bar: TabBarScroll::default(),
            add_menu_open: false,
            tab_menu: None,
            menu_place: MenuPlace::default(),
            focus,
            retry_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            carried: None,
            _subscriptions: subscriptions,
        };
        if this.group(cx).is_some_and(WindowGroup::bar_hidden) {
            crate::window_buttons::set_shown(window, false);
        }
        this
    }

    fn group<'a>(&self, cx: &'a App) -> Option<&'a WindowGroup> {
        self.groups.read(cx).get().group(&self.id)
    }

    fn panel<'a>(&self, id: &WindowPanelId, cx: &'a App) -> Option<&'a WindowPanel> {
        self.group(cx)?
            .panels()
            .iter()
            .find(|panel| panel.id() == id)
    }

    fn change<R>(
        &self,
        cx: &mut Context<'_, Self>,
        change: impl FnOnce(&mut WindowGroups) -> R,
    ) -> R {
        self.groups
            .update(cx, |groups, cx| groups.change(cx, change))
    }

    fn record_bounds(&self, window: &Window, cx: &mut Context<'_, Self>) {
        let bounds = crate::session_state::capture_window_bounds(window, cx).into_group();
        if self
            .group(cx)
            .is_some_and(|group| group.window() != Some(&bounds))
        {
            let id = self.id.clone();
            self.change(cx, |groups| groups.set_window(&id, bounds));
        }
    }

    /// Records where the window is and where its pages are, for a save that cannot wait.
    pub(crate) fn note_places(&self, window: &Window, cx: &mut Context<'_, Self>) {
        self.record_bounds(window, cx);
        for id in self.pages.keys() {
            self.note_place(id, cx);
        }
    }

    fn note_place(&self, id: &WindowPanelId, cx: &mut Context<'_, Self>) {
        let Some(place) = self.pages.get(id).and_then(|page| page.place(cx)) else {
            return;
        };
        if self
            .panel(id, cx)
            .is_some_and(|panel| panel.destination() != place.as_ref())
        {
            self.change(cx, |groups| groups.navigate(id, place));
        }
    }

    // What the user does.

    /// Adds a panel of `kind` at the end and shows it, unless it opens `behind` the one that shows.
    /// `address` is a Browser's; one that is not safe to save opens all the same.
    pub(crate) fn open(
        &mut self,
        kind: RightPanelTab,
        address: Option<&str>,
        behind: bool,
        cx: &mut Context<'_, Self>,
    ) -> Result<WindowPanelId, PanelRefused> {
        self.add_menu_open = false;
        let id = self.id.clone();
        let shown = self.group(cx).map(|group| group.active().id().clone());
        let opened = self.change(cx, |groups| {
            let opened = groups.open(&id, kind, address.and_then(Destination::url))?;
            if behind && let Some(shown) = &shown {
                groups.select(shown);
            }
            Ok(opened)
        })?;
        if let Some(address) = address {
            self.opened.insert(opened.clone(), address.to_owned());
        }
        cx.notify();
        Ok(opened)
    }

    /// As [`Self::open`], asked for from outside this window. The panel that hides gives the
    /// keyboard back.
    pub(crate) fn add(
        &mut self,
        kind: RightPanelTab,
        address: Option<&str>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<WindowPanelId, PanelRefused> {
        let opened = self.open(kind, address, false, cx)?;
        window.focus(&self.focus, cx);
        Ok(opened)
    }

    /// Closes the open menu, as a press beside it does.
    fn dismiss_menus(&mut self, cx: &mut Context<'_, Self>) -> bool {
        let open = self.tab_menu.take().is_some() | std::mem::take(&mut self.add_menu_open);
        if open {
            cx.notify();
        }
        open
    }

    pub(crate) fn select(
        &mut self,
        id: &WindowPanelId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.group(cx).is_none_or(|group| group.active().id() == id) {
            return;
        }
        // The panel that hides gives the keyboard back.
        window.focus(&self.focus, cx);
        self.change(cx, |groups| groups.select(id));
    }

    /// Closes panel `id`, and the window with its last one.
    pub(crate) fn close(
        &mut self,
        id: &WindowPanelId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.dismiss_menus(cx);
        window.focus(&self.focus, cx);
        self.end(id, window, cx);
    }

    /// Ends panel `id`, and the window with its last one. Whether the window went.
    fn end(&mut self, id: &WindowPanelId, window: &mut Window, cx: &mut Context<'_, Self>) -> bool {
        let closed = self.change(cx, |groups| groups.close(id));
        self.end_pages(id, cx);
        let ended = closed.is_some_and(|closed| closed.group_ended);
        if ended {
            window.remove_window();
        }
        ended
    }

    /// Closes `panels` for an agent, all or none: none while any of them holds work, and then the
    /// error names those. Whether the window went with them. The user's keyboard and menus stay,
    /// except those of a panel that closes.
    pub(crate) fn close_idle(
        &mut self,
        panels: &[WindowPanelId],
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<bool, String> {
        let mut held = Vec::new();
        for id in panels {
            let panel = self.panel(id, cx).cloned();
            if let Some(panel) = panel
                && let Some(work) = self.work(&panel, cx)
            {
                held.push(format!(
                    "{} {}: {work}",
                    id.as_str(),
                    self.title(&panel, cx)
                ));
            }
        }
        if !held.is_empty() {
            return Err(format!("Conn closed nothing. {}.", held.join("; ")));
        }
        if self
            .tab_menu
            .as_ref()
            .is_some_and(|(id, _)| panels.contains(id))
        {
            self.tab_menu = None;
        }
        let shown = self.group(cx).map(|group| group.active().id().clone());
        if shown.is_some_and(|shown| panels.contains(&shown)) {
            window.focus(&self.focus, cx);
        }
        let mut ended = false;
        for id in panels {
            ended |= self.end(id, window, cx);
        }
        cx.notify();
        Ok(ended)
    }

    /// What closing `panel` would lose or cut off, in any profile: its pages of all of them end.
    fn work(&self, panel: &WindowPanel, cx: &mut App) -> Option<&'static str> {
        let id = panel.id();
        let parked = self.parked.values().map(|parked| &parked.pages);
        let pages = std::iter::once(&self.pages).chain(parked);
        let work = pages
            .filter_map(|pages| pages.get(id))
            .find_map(|page| page.work(cx));
        // What it had before a restart, and did not show since.
        work.or_else(|| {
            let left = PanelSessions::any_holds_text(
                |key| {
                    let owner = key.split('\u{1f}').next();
                    owner.is_some_and(|owner| is_page_key_of(owner, id.as_str()))
                },
                cx,
            );
            left.then_some(TYPED_TEXT)
        })
        .or_else(|| {
            #[cfg(feature = "panel-database")]
            if DatabasePanel::general_panels_hold_sql(|key| is_page_key_of(key, id.as_str()), cx) {
                return Some(database_work(DatabaseWork::UnsavedSql));
            }
            None
        })
    }

    /// `CloseWindow` (`⌘W`): closes the panel that shows.
    pub(crate) fn close_active(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        match self.group(cx).map(|group| group.active().id().clone()) {
            Some(id) => self.close(&id, window, cx),
            None => window.remove_window(),
        }
    }

    /// The user closes the window: its group and pages are gone for good.
    fn forget(&mut self, cx: &mut Context<'_, Self>) {
        let panels: Vec<WindowPanelId> = self
            .group(cx)
            .map(|group| group.panels().iter().map(|p| p.id().clone()).collect())
            .unwrap_or_default();
        self.change(cx, |groups| {
            for id in &panels {
                groups.close(id);
            }
        });
        for id in &panels {
            self.end_pages(id, cx);
        }
    }

    /// `ToggleSidebar` (`⌘B`): hides the bar, or brings it back.
    pub(crate) fn toggle_bar(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        let Some(hidden) = self.group(cx).map(WindowGroup::bar_hidden) else {
            return;
        };
        self.dismiss_menus(cx);
        let id = self.id.clone();
        self.change(cx, |groups| groups.set_bar_hidden(&id, !hidden));
        crate::window_buttons::set_shown(window, hidden);
    }

    // What the app hands on.

    pub(crate) fn set_tokens(&mut self, tokens: &Tokens, cx: &mut Context<'_, Self>) {
        self.links.tokens = tokens.clone();
        for page in self.pages.values() {
            page.set_tokens(tokens, cx);
        }
        cx.notify();
    }

    pub(crate) fn set_connection(
        &mut self,
        connection: Option<&Connection>,
        cx: &mut Context<'_, Self>,
    ) {
        self.links.connection = connection.cloned();
        for page in self.pages.values() {
            if let Page::Web { host, .. } = page {
                host.update(cx, |host, cx| host.set_connection(connection.cloned(), cx));
            }
        }
    }

    pub(crate) fn set_fleet(&mut self, fleet: &DeviceFleet, cx: &mut Context<'_, Self>) {
        self.links.fleet = fleet.clone();
        for page in self.pages.values() {
            if let Page::Device(device) = page {
                device.update(cx, |device, cx| device.set_fleet(fleet.clone(), cx));
            }
        }
    }

    /// Takes the profile's registrations. The page of a panel whose registration changed goes, and
    /// a new one is made from the new registration where it was.
    pub(crate) fn set_addons(&mut self, addons: Arc<[PanelAddon]>, cx: &mut Context<'_, Self>) {
        let previous = std::mem::replace(&mut self.links.addons, addons);
        let find = |addons: &[PanelAddon], id: &str| -> Option<PanelAddon> {
            addons.iter().find(|addon| addon.manifest.id == id).cloned()
        };
        let stale: Vec<WindowPanelId> = self
            .pages
            .iter()
            .filter(|(_, page)| matches!(page, Page::Web { .. }))
            .filter(|(id, _)| {
                let kind = self.panel(id, cx).map(WindowPanel::kind);
                kind.and_then(RightPanelTab::addon_id).is_none_or(|addon| {
                    !find(&previous, addon)
                        .zip(find(&self.links.addons, addon))
                        .is_some_and(|(before, now)| before.same_host(&now))
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.note_place(&id, cx);
            self.pages.remove(&id);
        }
        cx.notify();
    }

    /// Another profile is bound. Its panels are the same, but every page of the one before is put
    /// away until that profile is bound again: hidden, and as it was left.
    pub(crate) fn show_profile(&mut self, scope: Option<i64>, cx: &mut Context<'_, Self>) {
        if self.links.scope == scope {
            return;
        }
        for id in self.pages.keys() {
            self.note_place(id, cx);
        }
        let panels: Vec<WindowPanel> = self
            .group(cx)
            .map(|group| group.panels().to_vec())
            .unwrap_or_default();
        let mut left = ParkedProfile {
            opened: std::mem::take(&mut self.opened),
            addons: Some(Arc::clone(&self.links.addons)),
            ..ParkedProfile::default()
        };
        for panel in &panels {
            if let Some(place) = panel.destination() {
                left.places.insert(panel.id().clone(), place.clone());
            }
        }
        left.pages = std::mem::take(&mut self.pages);
        for page in left.pages.values() {
            page.set_visible(false, cx);
        }
        self.parked.insert(self.links.scope, left);
        self.links.scope = scope;
        let mut next = self.parked.remove(&scope).unwrap_or_default();
        self.opened = next.opened;
        if let Some(addons) = next.addons {
            // Its pages were made from these; the next registrations tell which still fit.
            self.links.addons = addons;
        }
        for (id, page) in next.pages {
            // What changed while it was away.
            page.set_tokens(&self.links.tokens, cx);
            match &page {
                Page::Web { host, .. } => {
                    let connection = self.links.connection.clone();
                    host.update(cx, |host, cx| host.set_connection(connection, cx));
                }
                Page::Device(device) => {
                    let fleet = self.links.fleet.clone();
                    device.update(cx, |device, cx| device.set_fleet(fleet, cx));
                }
                Page::Browser(_) => {}
                #[cfg(feature = "panel-database")]
                Page::Database(_) => {}
            }
            self.pages.insert(id, page);
        }
        self.change(cx, |groups| {
            for panel in &panels {
                groups.navigate(panel.id(), next.places.remove(panel.id()));
            }
        });
        cx.notify();
    }

    // Pages.

    fn sync_visibility(&self, cx: &mut Context<'_, Self>) {
        let active = self.group(cx).map(|group| group.active().id().clone());
        for (id, page) in &self.pages {
            page.set_visible(self.on_screen && active.as_ref() == Some(id), cx);
        }
    }

    /// Panel `id` closed for good: its page ends in every profile, and with a web panel its session
    /// and what it may do on the Nodes.
    fn end_pages(&mut self, id: &WindowPanelId, cx: &mut Context<'_, Self>) {
        self.opened.remove(id);
        let parked = self.parked.values_mut().filter_map(|parked| {
            parked.opened.remove(id);
            parked.places.remove(id);
            parked.pages.remove(id)
        });
        for page in self.pages.remove(id).into_iter().chain(parked) {
            match page {
                Page::Web { host, .. } => host.update(cx, |host, cx| host.tab_closed(cx)),
                // Dropping the page closes its Chromium view, or its screen.
                Page::Browser(_) | Page::Device(_) => {}
                #[cfg(feature = "panel-database")]
                Page::Database(_) => {}
            }
        }
        #[cfg(feature = "panel-database")]
        DatabasePanel::forget_general_panels(|key| is_page_key_of(key, id.as_str()), cx);
    }

    /// Makes the page of `panel` when it shows for the first time, or takes over the one an update
    /// carried here for it.
    fn ensure_page(
        &mut self,
        panel: &WindowPanel,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let id = panel.id();
        if self.pages.contains_key(id) || !self.may_make(panel.kind()) {
            return;
        }
        let making = Making {
            scope: self.links.scope,
            addons: Arc::clone(&self.links.addons),
            place: panel.destination().cloned(),
            opened: self.opened.get(id).cloned(),
        };
        let Some(page) = self.make_page(panel, &making, window, cx) else {
            return;
        };
        self.opened.remove(id);
        self.pages.insert(id.clone(), page);
        self.sync_visibility(cx);
    }

    /// The page of web panel `id`, made hidden when it has none, with its registration. The error
    /// says why there is none.
    pub(crate) fn web_page(
        &mut self,
        id: &WindowPanelId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<(Entity<WebPanelHost>, PanelAddon), String> {
        let gone = || "This panel is closed.".to_owned();
        let panel = self.panel(id, cx).cloned().ok_or_else(gone)?;
        let Some(addon) = panel.kind().addon_id() else {
            let name = pages::window_panel_name(panel.kind(), &self.links.addons);
            return Err(format!("{name} has no tools that agents can call."));
        };
        self.ensure_page(&panel, window, cx);
        let mut addons = self.links.addons.iter();
        let registered = addons.find(|registered| registered.manifest.id == addon);
        match (self.pages.get(id), registered) {
            (Some(Page::Web { host, .. }), Some(addon)) => Ok((host.clone(), addon.clone())),
            (_, registered) => Err(registered
                .and_then(PanelAddon::unavailable_reason)
                .unwrap_or_else(|| self.missing_message(addon))),
        }
    }

    /// The page of `panel` in the profile of `making`, new or taken over from the outgoing app.
    /// `None` when no registration says what it is.
    fn make_page(
        &self,
        panel: &WindowPanel,
        making: &Making,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Page> {
        Some(match panel.kind() {
            RightPanelTab::Browser => self.make_browser(panel, making, window, cx),
            #[cfg(feature = "panel-database")]
            RightPanelTab::Database => {
                let tokens = self.links.tokens.clone();
                let key = page_key(panel.id(), making.scope);
                Page::Database(cx.new(|cx| DatabasePanel::general(key, tokens, window, cx)))
            }
            RightPanelTab::Device => self.make_device(window, cx),
            RightPanelTab::Addon(addon) => self.make_web_page(panel, addon, making, window, cx)?,
            _ => return None,
        })
    }

    fn make_browser(
        &self,
        panel: &WindowPanel,
        making: &Making,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Page {
        let id = panel.id().clone();
        let browser = pages::browser_page(
            self.links.tokens.clone(),
            self.card_clip.clone(),
            window,
            cx,
        );
        browser.update(cx, |browser, _| browser.withhold_from_annotator());
        cx.subscribe(&browser, {
            let id = id.clone();
            move |this, page, event: &BrowserTabEvent, cx| {
                // The page of another profile, or of a tab that closed: what it does is not for
                // this one.
                if !matches!(this.pages.get(&id), Some(Page::Browser(shown)) if *shown == page) {
                    return;
                }
                match event {
                    BrowserTabEvent::TitleChanged => cx.notify(),
                    BrowserTabEvent::AddressChanged => this.note_place(&id, cx),
                    BrowserTabEvent::NavChanged => {}
                    BrowserTabEvent::OpenTab(request) => {
                        this.open_address(&request.url, request.background, cx);
                    }
                }
            }
        })
        .detach();
        #[cfg(feature = "panel-web-toolbar")]
        {
            let toolbar = browser.read(cx).laravel_toolbar();
            cx.subscribe_in(
                &toolbar,
                window,
                |this, _, event: &WebToolbarEvent, window, cx| match event {
                    WebToolbarEvent::OpenQuery(sql) => this.open_query(sql.clone(), window, cx),
                    // Files belong to a thread's folder.
                    WebToolbarEvent::OpenSource { .. } => {}
                },
            )
            .detach();
        }
        let left = self.left_page(&id, making.scope);
        let first = match (&making.opened, &making.place) {
            _ if left.is_some() => None,
            (Some(url), _) => Some((url.clone(), Navigation::User)),
            (None, Some(Destination::Url { url })) => {
                Some((url.as_str().to_owned(), Navigation::Restore))
            }
            _ => None,
        };
        let start = pages::BrowserStart {
            first,
            ..pages::BrowserStart::default()
        };
        pages::start_browser(&browser, start, cx);
        if let Some(left) = left {
            let url = match &making.place {
                Some(Destination::Url { url }) => Some(url.as_str().to_owned()),
                _ => None,
            };
            browser.update(cx, |browser, cx| {
                browser.take_over(left.host, left.page, url, left.focused, cx);
                if left.typed {
                    browser.typed_before();
                }
            });
        }
        Page::Browser(browser)
    }

    fn make_device(&self, window: &mut Window, cx: &mut Context<'_, Self>) -> Page {
        let device = pages::device_page(
            self.links.tokens.clone(),
            self.card_clip.clone(),
            window,
            cx,
        );
        device.update(cx, |device, _| device.withhold_annotations());
        cx.subscribe(&device, |_, _, _: &device::RefreshVirtualMachines, cx| {
            cx.emit(PanelWindowEvent::RefreshVirtualMachines);
        })
        .detach();
        let fleet = self.links.fleet.clone();
        pages::start_device(&device, fleet, None, device_view(false), cx);
        Page::Device(device)
    }

    /// What the page of web panel `addon` is told: nothing of any thread.
    fn web_context(owner_key: String, addon: &PanelAddon) -> WebPanelContext {
        WebPanelContext {
            #[cfg(feature = "panel-api")]
            requests_scope: Some(conn_api_client::store::ApiProjectScope::general()),
            owner_key,
            settings: addon.manifest.settings.clone(),
            ..WebPanelContext::default()
        }
    }

    fn make_web_page(
        &self,
        panel: &WindowPanel,
        addon_id: &str,
        making: &Making,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Page> {
        let id = panel.id().clone();
        let addon = making
            .addons
            .iter()
            .find(|addon| addon.manifest.id == addon_id && addon.placeholder.is_none())
            .filter(|addon| !addon.manifest.needs_project)?;
        let host = pages::web_page(
            addon,
            self.links.tokens.clone(),
            Self::web_context(page_key(&id, making.scope), addon),
            self.links.connection.clone(),
            Arc::clone(&self.links.orbit_tasks),
            self.card_clip.clone(),
            window,
            cx,
        );
        host.update(cx, |host, cx| {
            host.belong_to_no_thread(cx);
            host.set_tab_open(true);
            #[cfg(feature = "panel-mcp")]
            host.bind_mcp_editor(&super::McpEditorScope::General, false, None, cx);
        });
        let scope = making.scope;
        cx.subscribe_in(
            &host,
            window,
            move |this, _, event: &WebPanelEvent, window, cx| {
                // Another profile is bound, or the tab closed: nothing this page asks for counts.
                if this.links.scope == scope && this.pages.contains_key(&id) {
                    this.page_asked(&id, event, window, cx);
                }
            },
        )
        .detach();
        if let Some(Destination::Route { route }) = &making.place {
            host.update(cx, |host, cx| host.follow_route(route.as_str(), cx));
        }
        if let Some(left) = self.left_page(panel.id(), scope) {
            host.update(cx, |host, cx| host.take_over(left.host, left.page, cx));
        }
        Some(Page::Web {
            host,
            pull_request: PullRequestOpens::default(),
        })
    }

    // What pages ask for.

    fn page_asked(
        &mut self,
        id: &WindowPanelId,
        event: &WebPanelEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            WebPanelEvent::CallsFinished | WebPanelEvent::PageChanged => {}
            WebPanelEvent::AddressChanged => self.note_place(id, cx),
            // A tool asks for the user: they see the page, and keep the keyboard.
            WebPanelEvent::FocusRequested => {
                self.select(id, window, cx);
                crate::window_buttons::order_front(window);
            }
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            WebPanelEvent::OpenQuery(sql) => self.open_query(sql.clone(), window, cx),
            // Files belong to a thread's folder.
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            WebPanelEvent::OpenSource { .. } => {}
            WebPanelEvent::OpenTab { url, background } => self.open_address(url, *background, cx),
            WebPanelEvent::HostAction(action) => self.act(id, action, window, cx),
            WebPanelEvent::OpenPullRequest {
                host,
                repository,
                number,
                answer,
            } => {
                let target = PullRequestTarget::from_link(Some(host), repository, *number, "");
                self.answer_pull_request(id, target.map(PullRequestCall::new), answer, window, cx);
            }
        }
    }

    fn act(
        &mut self,
        id: &WindowPanelId,
        action: &HostPanelAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if pages::act_outside(action) {
            return;
        }
        match action {
            HostPanelAction::OpenTab { url, background } => {
                self.open_address(url, *background, cx);
            }
            HostPanelAction::StartOrchestratorThread { prompt } => {
                cx.emit(PanelWindowEvent::StartOrchestratorThread(prompt.clone()));
            }
            HostPanelAction::OpenTaskAgent {
                environment_id,
                thread_id,
                ..
            } => cx.emit(PanelWindowEvent::OpenTaskAgent {
                environment_id: environment_id.clone(),
                thread_id: thread_id.clone(),
            }),
            HostPanelAction::OpenPullRequestsInbox => {
                let mission_control = self.mission_control(id, window, cx);
                if let Some(Page::Web { host, .. }) = self.pages.get(&mission_control) {
                    host.update(cx, |host, cx| {
                        let args = serde_json::json!({ "tab": "pull-requests" });
                        let any = ToolCallContextScope::Any;
                        drop(host.invoke_tool_with(
                            "orbit_navigate",
                            args,
                            TOOL_CALL_TIMEOUT,
                            any,
                            cx,
                        ));
                    });
                }
            }
            // The agent's conversation is in the main window, not over this page.
            HostPanelAction::CloseTaskAgent | HostPanelAction::PullRequestDraft { .. } => {}
            // The page heard that they need a thread (`WebPanelHost::belong_to_no_thread`).
            HostPanelAction::SendPrompt { .. } | HostPanelAction::OpenPullRequestCode(_) => {}
            // Its page's own event, which has someone to answer to, and `act_outside`'s.
            HostPanelAction::OpenPullRequest { .. }
            | HostPanelAction::OpenIssue { .. }
            | HostPanelAction::OpenExternal { .. }
            | HostPanelAction::ConnectGitHub => {}
        }
    }

    /// Opens `url` in a new browser tab of this window.
    fn open_address(&mut self, url: &str, background: bool, cx: &mut Context<'_, Self>) {
        let _ = self.open(RightPanelTab::Browser, Some(url), background, cx);
    }

    /// Shows `sql` in this window's Database panel, without running it.
    #[cfg(feature = "panel-web-toolbar")]
    fn open_query(&mut self, sql: String, window: &mut Window, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-database")]
        {
            let Ok(id) = self.show_kind(&RightPanelTab::Database, None, window, cx) else {
                return;
            };
            if let Some(Page::Database(database)) = self.pages.get(&id) {
                database.update(cx, |database, cx| database.set_agent_sql(sql, cx));
            }
        }
        #[cfg(not(feature = "panel-database"))]
        let _ = (sql, window, cx);
    }

    /// Shows this window's panel of `kind`: `preferred` when it is one, else the first, else a new
    /// one. Its page is there afterwards.
    fn show_kind(
        &mut self,
        kind: &RightPanelTab,
        preferred: Option<&WindowPanelId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<WindowPanelId, PanelRefused> {
        let group = self.group(cx).ok_or(PanelRefused::Group)?;
        let mut of_kind = group.panels().iter().filter(|panel| panel.kind() == kind);
        let found = of_kind
            .clone()
            .find(|panel| Some(panel.id()) == preferred)
            .or_else(|| of_kind.next())
            .map(|panel| panel.id().clone());
        let id = match found {
            Some(id) => {
                self.select(&id, window, cx);
                id
            }
            None => self.open(kind.clone(), None, false, cx)?,
        };
        if let Some(panel) = self.panel(&id, cx).cloned() {
            self.ensure_page(&panel, window, cx);
        }
        Ok(id)
    }

    /// The Mission Control of this window that page `from` asks for: itself, when it is one.
    fn mission_control(
        &mut self,
        from: &WindowPanelId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> WindowPanelId {
        let kind = RightPanelTab::Addon(addons::MISSION_CONTROL_ADDON_ID.to_owned());
        self.show_kind(&kind, Some(from), window, cx)
            .unwrap_or_else(|_| from.clone())
    }

    /// Page `from` asked for `call`, and hears how it ended.
    fn answer_pull_request(
        &mut self,
        from: &WindowPanelId,
        call: Result<PullRequestCall, PullRequestFailure>,
        answer: &HostActionAnswer,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let id = self.mission_control(from, window, cx);
        match call {
            Ok(call) => {
                let (opened, answer) = (self.open_pull_request(&id, call, cx), answer.clone());
                cx.spawn(async move |_, _| {
                    if let Ok(outcome) = opened.await {
                        answer.send(outcome.map(drop).map_err(|failure| HostActionFailure {
                            invalid: failure.error == PullRequestError::Invalid,
                            message: failure.to_string(),
                        }));
                    }
                })
                .detach();
            }
            Err(failure) => {
                answer.send(Err(HostActionFailure {
                    invalid: failure.error == PullRequestError::Invalid,
                    message: failure.to_string(),
                }));
                if let Some(Page::Web { pull_request, .. }) = self.pages.get_mut(&id) {
                    pull_request.refuse((None, None), failure);
                }
            }
        }
        cx.notify();
    }

    /// Opens a pull request in this window's Mission Control `id`, by the route every other one
    /// takes ([`AskedPage`]). It selects nothing.
    pub(crate) fn open_pull_request(
        &mut self,
        id: &WindowPanelId,
        call: PullRequestCall,
        cx: &mut Context<'_, Self>,
    ) -> oneshot::Receiver<Opened> {
        let (tx, rx) = oneshot::channel();
        let Some(Page::Web { host, pull_request }) = self.pages.get_mut(id) else {
            let why = pages::missing_addon(addons::MISSION_CONTROL_ADDON_ID);
            let _ = tx.send(Err(call.failed(PullRequestError::Failed).because(why)));
            return rx;
        };
        let ticket = pull_request.begin((None, None), call.clone());
        let asked = AskedPage::new(host, cx);
        let id = id.clone();
        cx.spawn(async move |this, cx| {
            let latest = |cx: &mut gpui_kit::AsyncApp| {
                this.read_with(cx, |this, _| match this.pages.get(&id) {
                    Some(Page::Web { pull_request, .. }) => pull_request.is_latest(&ticket),
                    _ => false,
                })
                .unwrap_or_default()
            };
            let outcome = asked.open(&call, latest, cx).await;
            let failure = outcome.as_ref().err().cloned();
            if let Some(failure) = &failure {
                log::warn!("did not open {}: {}", call.target, failure.error.code());
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(Page::Web { pull_request, .. }) = this.pages.get_mut(&id) {
                    pull_request.finish(&ticket, failure);
                }
                this.note_place(&id, cx);
                cx.notify();
            });
            let _ = tx.send(outcome);
        })
        .detach();
        rx
    }

    // What it draws.

    /// What panel `panel`'s tab says: a page's title, else the panel's name.
    #[must_use]
    pub(crate) fn title(&self, panel: &WindowPanel, cx: &App) -> String {
        if let Some(url) = self.opened.get(panel.id()) {
            return conn_state::browser_tab_title("", url);
        }
        match (self.pages.get(panel.id()), panel.destination()) {
            (Some(Page::Browser(browser)), _) => browser.read(cx).tab_title(),
            (None, Some(Destination::Url { url })) => {
                conn_state::browser_tab_title("", url.as_str())
            }
            _ => pages::window_panel_name(panel.kind(), &self.links.addons),
        }
    }

    /// The name of the panel that shows, and how many more the window has.
    #[must_use]
    pub(crate) fn shown_title(&self, cx: &App) -> Option<(String, usize)> {
        let group = self.group(cx)?;
        Some((self.title(group.active(), cx), group.panels().len() - 1))
    }

    fn strip_tab(&self, panel: &WindowPanel, cx: &App) -> Option<StripTab> {
        let kind = pages::window_panel_name(panel.kind(), &self.links.addons);
        let kind = kind.to_ascii_lowercase().replace(' ', "-");
        Some(StripTab {
            id: TabId::new(panel.id().as_str())?,
            label: self.title(panel, cx).into(),
            // Two panels of a kind are told apart by nothing but their ids.
            ax_slug: format!("{kind}.{}", panel.id().as_str()),
            icon: panel_tab_icon_path(panel.kind(), &self.links.addons),
        })
    }

    fn render_bar(
        &self,
        group: &WindowGroup,
        window_height: Pixels,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let tokens = &self.links.tokens;
        let look = StripLook {
            radius: chrome::BAR_CONTROL_RADIUS_PX,
            add_button: chrome::BAR_CONTROL_PX,
            menu_gap: BAR_GAP_PX,
            fg: hsla(tokens.foreground),
            muted: hsla(chrome::muted_on_window_bar(tokens)),
            fill: chrome::selected_fill(tokens),
            add_hover: chrome::hover_fill(tokens),
            close_hover: chrome::hover_fill(tokens),
        };
        let view = cx.entity();
        let on = |act: fn(&mut Self, WindowPanelId, &mut Window, &mut Context<'_, Self>)| {
            let view = view.clone();
            Rc::new(move |tab: TabId, window: &mut Window, cx: &mut App| {
                if let Some(id) = WindowPanelId::parse(tab.as_str()) {
                    view.update(cx, |this, cx| act(this, id, window, cx));
                }
            })
        };
        let active = TabId::new(group.active().id().as_str());
        let strip = render_tab_strip(
            TabStrip {
                tabs: group
                    .panels()
                    .iter()
                    .filter_map(|panel| self.strip_tab(panel, cx))
                    .collect(),
                active: active.as_ref(),
                scroll: &self.tab_bar,
                header: None,
                label: "Panels in this window",
                sole_is_title: true,
                look,
            },
            TabStripCallbacks {
                on_select: on(|this, id, window, cx| this.select(&id, window, cx)),
                on_close: Some(on(|this, id, window, cx| this.close(&id, window, cx))),
                on_move: {
                    let view = view.clone();
                    Rc::new(move |tab, onto, _, cx| {
                        view.update(cx, |this, cx| this.move_tab(&tab, &onto, cx));
                    })
                },
                on_menu: Some({
                    let view = view.clone();
                    Rc::new(move |tab, at, window, cx| {
                        view.update(cx, |this, cx| {
                            // Its keys come to the window, not to the page.
                            window.focus(&this.focus, cx);
                            this.add_menu_open = false;
                            this.tab_menu = WindowPanelId::parse(tab.as_str()).map(|id| (id, at));
                            cx.notify();
                        });
                    })
                }),
            },
        );
        let toggle_menu: Rc<dyn Fn(&mut Window, &mut App)> = {
            let view = view.clone();
            Rc::new(move |window, cx| {
                view.update(cx, |this, cx| {
                    window.focus(&this.focus, cx);
                    this.tab_menu = None;
                    this.add_menu_open = !this.add_menu_open;
                    cx.notify();
                });
            })
        };
        let closing = view.clone();
        let menu = self.add_menu_open.then(|| {
            render_add_menu(AddMenu {
                tokens,
                items: window_menu_items(&self.links.addons),
                addons: &self.links.addons,
                window_height: Some(window_height),
                place: Some(self.menu_place.clone()),
                top: look.add_button + look.menu_gap,
                on_add_tab: Rc::new(move |kind, _, cx| {
                    view.update(cx, |this, cx| {
                        let _ = this.open(kind, None, false, cx);
                    });
                }),
                on_dismiss: Rc::new(move |_, cx| {
                    closing.update(cx, |this, cx| this.dismiss_menus(cx));
                }),
                windows: None,
            })
            .into_any_element()
        });
        let add = render_add_button(look, "Add panel", Some(tokens), toggle_menu, menu);
        let bar = h_flex()
            .id("panel-window-bar")
            .test_support()
            .a11y(
                gpui_kit::Role::Toolbar,
                "panel-window.bar",
                "Panel window bar",
            )
            .w_full()
            .h(px(BAR_HEIGHT_PX))
            .flex_shrink_0()
            .pl(px(FIRST_TAB_PX))
            .pr(px(BAR_BARE_PX))
            .gap(px(BAR_GAP_PX))
            .items_center();
        window_drag_area(bar)
            .child(strip)
            .child(self.menu_place.trigger(add))
    }

    /// Moves tab `tab` to the place of `onto`.
    fn move_tab(&mut self, tab: &TabId, onto: &TabId, cx: &mut Context<'_, Self>) {
        let (Some(id), Some(onto)) = (
            WindowPanelId::parse(tab.as_str()),
            WindowPanelId::parse(onto.as_str()),
        ) else {
            return;
        };
        let place = self
            .group(cx)
            .and_then(|group| group.panels().iter().position(|panel| *panel.id() == onto));
        if let Some(place) = place.filter(|_| self.panel(&id, cx).is_some()) {
            self.change(cx, |groups| groups.move_panel(&id, place));
        }
    }

    fn render_panel(
        &mut self,
        panel: &WindowPanel,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        self.ensure_page(panel, window, cx);
        let page = self.render_page(panel, cx);
        match self.stand_in(panel, cx) {
            Some(stand_in) => div()
                .relative()
                .size_full()
                .child(page)
                .child(stand_in)
                .into_any_element(),
            None => page,
        }
    }

    fn render_page(&self, panel: &WindowPanel, cx: &mut Context<'_, Self>) -> AnyElement {
        let id = panel.id();
        match self.pages.get(id) {
            Some(Page::Browser(page)) => page.clone().into_any_element(),
            #[cfg(feature = "panel-database")]
            Some(Page::Database(page)) => page.clone().into_any_element(),
            Some(Page::Device(page)) => page.clone().into_any_element(),
            Some(Page::Web { host, pull_request }) => div()
                .flex()
                .flex_col()
                .size_full()
                .children(self.render_failure(id, pull_request, cx))
                .child(div().flex_1().min_h_0().w_full().child(host.clone()))
                .into_any_element(),
            // It waits for the outgoing app of an update.
            None if !self.may_make(panel.kind()) => div().size_full().into_any_element(),
            None => self.render_missing(panel, cx),
        }
    }

    fn render_failure(
        &self,
        id: &WindowPanelId,
        opens: &PullRequestOpens,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let (call, failure) = opens.failure(&(None, None))?;
        let (view, id) = (cx.entity(), id.clone());
        let retry = call.cloned().map(|call| {
            let (view, id) = (view.clone(), id.clone());
            move |_: &mut Window, cx: &mut App| {
                view.update(cx, |this, cx| {
                    drop(this.open_pull_request(&id, call.clone(), cx));
                });
            }
        });
        let dismiss = move |_: &mut Window, cx: &mut App| {
            view.update(cx, |this, cx| {
                if let Some(Page::Web { pull_request, .. }) = this.pages.get_mut(&id) {
                    pull_request.forget(&(None, None));
                }
                cx.notify();
            });
        };
        let message = failure.message().to_owned();
        Some(pages::pull_request_failure(
            message,
            &self.links.tokens,
            retry,
            dismiss,
        ))
    }

    /// What web panel `id`'s place says when no registration says why it is empty.
    fn missing_message(&self, id: &str) -> String {
        let needs_project = self
            .links
            .addons
            .iter()
            .any(|addon| addon.manifest.id == id && addon.manifest.needs_project);
        if needs_project {
            "This panel opens only in a project thread.".to_owned()
        } else {
            pages::missing_addon(id)
        }
    }

    /// Why `panel` shows no page.
    fn render_missing(&self, panel: &WindowPanel, cx: &mut Context<'_, Self>) -> AnyElement {
        let Some(id) = panel.kind().addon_id() else {
            return chrome::empty_state(
                &self.links.tokens,
                "This panel is not enabled in this build.",
            )
            .into_any_element();
        };
        let missing = pages::missing_addon_state(
            id,
            self.missing_message(id),
            &self.links.addons,
            &self.retry_focus,
            &self.card_clip,
            &self.links.tokens,
            cx.listener(|_, _, _, cx| cx.emit(PanelWindowEvent::RetryPanelRegistration)),
        );
        div()
            .id("panel-window-missing")
            .test_support()
            .size_full()
            .child(missing)
            .into_any_element()
    }

    fn render_menu(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        let (id, at) = self.tab_menu.clone()?;
        let view = cx.entity();
        let close = TabMenuItem {
            id: "close".into(),
            label: "Close tab".into(),
            note: None,
            icon: "superhero/close.svg",
            separator_before: false,
            on_press: {
                let view = view.clone();
                Rc::new(move |window, cx| {
                    view.update(cx, |this, cx| this.close(&id, window, cx));
                })
            },
        };
        Some(render_tab_menu(
            vec![close],
            at,
            &self.links.tokens,
            &self.menu_place,
            move |_, cx| {
                view.update(cx, |this, cx| this.dismiss_menus(cx));
            },
        ))
    }

    /// `⌘T`: another Browser from a Browser that has the keyboard, else the "+" menu.
    fn new_panel(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let browser = self.shown_browser(cx);
        if browser.is_some_and(|browser| browser.read(cx).has_keyboard(window, cx)) {
            if self.open(RightPanelTab::Browser, None, false, cx).is_ok()
                && let Some(panel) = self.group(cx).map(|group| group.active().clone())
            {
                self.ensure_page(&panel, window, cx);
                self.focus_address(window, cx);
            }
            return;
        }
        if self.group(cx).is_some_and(|group| !group.bar_hidden()) {
            self.tab_menu = None;
            self.add_menu_open = true;
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn shown_browser(&self, cx: &App) -> Option<Entity<BrowserPanel>> {
        match self.pages.get(self.group(cx)?.active().id())? {
            Page::Browser(browser) => Some(browser.clone()),
            _ => None,
        }
    }

    fn focus_address(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(browser) = self.shown_browser(cx) {
            browser.update(cx, |browser, cx| browser.focus_address(window, cx));
        }
    }

    /// Escape closes an open menu, and a panel's letter opens it while the "+" menu shows.
    fn key(&mut self, event: &gpui_kit::KeyDownEvent, cx: &mut Context<'_, Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if modifiers.control || modifiers.platform || modifiers.alt {
            return;
        }
        if keystroke.key == "escape" {
            if self.dismiss_menus(cx) {
                cx.stop_propagation();
            }
        } else if self.add_menu_open
            && let Some(item) = window_menu_items(&self.links.addons)
                .into_iter()
                .find(|item| item.available && item.shortcut.eq_ignore_ascii_case(&keystroke.key))
        {
            cx.stop_propagation();
            let _ = self.open(item.tab, None, false, cx);
        }
    }
}

impl Render for PanelWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let tokens = self.links.tokens.clone();
        let geometry = conn_theme::ShellGeometry::default();
        let root = div()
            .id("panel-window")
            .a11y_group("panel-window", "Panel window")
            .key_context("PanelWindow")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &NewRightPanelSurface, window, cx| {
                this.new_panel(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusBrowserAddress, window, cx| {
                this.focus_address(window, cx);
            }))
            .on_key_down(cx.listener(|this, event, _, cx| this.key(event, cx)))
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            // The same shell as the main window's, over the same material.
            .bg(hsla(outer_shell_fill(&tokens)))
            .font_family(crate::shell::UI_FONT)
            .text_size(px(geometry.ui_font_size_px))
            .line_height(px(geometry.ui_line_height_px))
            .text_color(hsla(tokens.foreground));
        let Some(group) = self.group(cx).cloned() else {
            // The window is closing.
            return root;
        };
        let name = pages::window_panel_name(group.active().kind(), &self.links.addons);
        let clip = self.card_clip.clone();
        let content = self.render_panel(group.active(), window, cx);
        // Opaque, unlike the main window's cards: only the bar and the edge around it are glass.
        let card = div()
            .on_children_prepainted(move |children, _, _| {
                if let [content] = children.as_slice() {
                    clip.set(*content, Corners::all(px(CARD_CORNER_PX)));
                }
            })
            .id("panel-window-card")
            .test_support()
            .a11y(
                gpui_kit::Role::TabPanel,
                format!("panel-window.panel.{}", group.active().id().as_str()),
                SharedString::from(name),
            )
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .mx(px(CARD_INSET_PX))
            .mb(px(CARD_INSET_PX))
            .when(group.bar_hidden(), |card| card.mt(px(CARD_INSET_PX)))
            .rounded(px(CARD_CORNER_PX))
            .bg(hsla(chrome::card_solid_fill(&tokens)))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(content),
            );
        let view = cx.weak_entity();
        let closes_menu = (self.add_menu_open || self.tab_menu.is_some()).then(|| {
            self.menu_place.closed_by_press_beside(move |cx| {
                let _ = view.update(cx, |this, cx| this.dismiss_menus(cx));
            })
        });
        let bar = (!group.bar_hidden())
            .then(|| self.render_bar(&group, window.viewport_size().height, cx));
        let handle = group.bar_hidden().then(|| {
            window_drag_area(
                div()
                    .id("panel-window-handle")
                    .test_support()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h(px(HIDDEN_BAR_DRAG_PX))
                    .occlude(),
            )
        });
        root.children(bar)
            .child(card)
            .children(handle)
            .children(self.render_menu(cx))
            .children(closes_menu)
            // Work in this window is activity too: the idle auto-reload waits for it.
            .child(crate::app::input_activity_probe())
    }
}

/// What panel `id`'s page and what it saves are known by, in the profile of `scope`.
fn page_key(id: &WindowPanelId, scope: Option<i64>) -> String {
    profile_key(id.as_str().to_owned(), scope)
}

/// The panel window that `handle` is, if it is one.
pub(crate) fn window_view(
    handle: gpui_kit::AnyWindowHandle,
    cx: &App,
) -> Option<Entity<PanelWindow>> {
    let root = handle.downcast::<gpui_kit::base::Root>()?;
    let root = root.read(cx).ok()?;
    root.view().clone().downcast::<PanelWindow>().ok()
}

#[cfg(test)]
impl PanelWindow {
    pub(crate) fn web_page_for_test(&self, id: &WindowPanelId) -> Option<Entity<WebPanelHost>> {
        match self.pages.get(id)? {
            Page::Web { host, .. } => Some(host.clone()),
            _ => None,
        }
    }

    pub(crate) fn browser_for_test(&self, id: &WindowPanelId) -> Option<Entity<BrowserPanel>> {
        match self.pages.get(id)? {
            Page::Browser(browser) => Some(browser.clone()),
            _ => None,
        }
    }

    pub(crate) fn device_for_test(&self, id: &WindowPanelId) -> Option<Entity<DevicePanel>> {
        match self.pages.get(id)? {
            Page::Device(device) => Some(device.clone()),
            _ => None,
        }
    }

    pub(crate) fn missing_for_test(&self, id: &str) -> String {
        self.missing_message(id)
    }

    #[cfg(feature = "panel-database")]
    pub(crate) fn database_for_test(&self, id: &WindowPanelId) -> Option<Entity<DatabasePanel>> {
        match self.pages.get(id)? {
            Page::Database(database) => Some(database.clone()),
            _ => None,
        }
    }

    /// The panel is as after a restart, before it shows.
    pub(crate) fn forget_page_for_test(&mut self, id: &WindowPanelId) {
        self.pages.remove(id);
    }

    pub(crate) fn has_page_for_test(&self, id: &WindowPanelId) -> bool {
        self.pages.contains_key(id)
    }

    pub(crate) fn links_for_test(&self) -> &WindowLinks {
        &self.links
    }

    pub(crate) fn card_corners_for_test(&self, frame: gpui_kit::Bounds<Pixels>) -> Corners<Pixels> {
        self.card_clip.frame_corners(frame)
    }

    pub(crate) fn act_for_test(
        &mut self,
        id: &WindowPanelId,
        action: &HostPanelAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.act(id, action, window, cx);
    }
}
