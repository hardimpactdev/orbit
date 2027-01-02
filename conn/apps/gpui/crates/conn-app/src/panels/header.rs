//! Right-panel header matching real Conn (`RightPanelTabs.tsx` + `PanelLayoutControls.tsx`):
//! open-panel tabs, `+` add-panel button with a `dropdown-glass` menu, and far-right
//! maximize and close/toggle controls. Bottom-dock is deferred (`docs/scope.md` #16), so its
//! button is not drawn.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use conn_state::thread_tabs::TabId;
use conn_state::{PanelSurface, RightPanelTab, WindowGroupId};
use conn_theme::{Appearance, Tokens};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::h_flex;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Bounds, Element, ElementId, GlobalElementId, Hsla, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, MouseButton, ParentElement, Pixels, Point,
    ScrollHandle, SharedString, Styled, TextRun, Window, canvas, div, px,
};

use super::addons::{DEFAULT_ADDON_ICON, PanelAddon};
use super::color::to_hsla;
use super::tab_menu::MenuPlace;
use crate::a11y::ConnA11yExt as _;
use crate::panels::chrome::{ConnTooltipExt as _, FloatingSurfaceExt as _};
use crate::shell::{muted_on_outer_shell, window_drag_area};

/// Header height (`--shell-header-height`, 44px).
pub(crate) const HEADER_HEIGHT_PX: f32 = 44.0;
/// Left inset on the tab strip (`pl-2`, 8px). Combined with the tab's `pl-2` (8px),
/// the first tab icon starts at 16px, aligning with panel content below.
const HEADER_PAD_START_PX: f32 = 8.0;
/// Right inset for the far-right layout controls (`--workspace-controls-right`, 11px).
const HEADER_PAD_END_PX: f32 = 11.0;
/// Between the header's parts.
const HEADER_GAP_PX: f32 = 4.0;
/// The route switcher's width: at most this, and at least its icon with its insets.
const ROUTE_MAX_WIDTH_PX: f32 = 150.0;
const ROUTE_MIN_WIDTH_PX: f32 = 26.0;
/// Open-panel tab height (`h-7`, 28px) and max width (`max-w-40`, 160px).
const TAB_HEIGHT_PX: f32 = 28.0;
const TAB_MAX_WIDTH_PX: f32 = 160.0;
/// Inset at both ends of a tab (`px-2`).
const TAB_PAD_PX: f32 = 8.0;
/// Tab pill corner radius (`rounded-lg`, 8px).
const TAB_RADIUS_PX: f32 = 8.0;
/// Right-panel control button corner radius (`--control-radius: 6px`).
pub(crate) use conn_ui::chrome::CONTROL_RADIUS_PX;
/// Add-panel `+` trigger button size (`size="icon-xs"` -> `sm:size-6`, 24px).
const ADD_BUTTON_SIZE_PX: f32 = 24.0;
/// Far-right layout toggle button size (`size="sm"` -> `sm:h-7 sm:min-w-7`, 28px).
const LAYOUT_BUTTON_SIZE_PX: f32 = 28.0;
/// Tab label font size (`text-sm`, 14px / 20px line height).
const TAB_FONT_SIZE_PX: f32 = 14.0;
const TAB_LINE_HEIGHT_PX: f32 = 20.0;
/// Standard header/tab icon size (`size-4`, 16px).
const HEADER_ICON_PX: f32 = 16.0;
/// Gap between a tab's icon slot and title (`gap-1`).
const TAB_GAP_PX: f32 = 4.0;
/// The tab's icon slot, which shows the close `X` while the tab is hovered
/// (`PanelTabCloseButton`: `size-5`, `rounded-sm`).
const TAB_CLOSE_SLOT_PX: f32 = 20.0;
const TAB_CLOSE_SLOT_RADIUS_PX: f32 = 4.0;
/// Dropdown-glass menu (`menu.tsx`): `rounded-xl` popup, `p-1` list, `min-w-[10rem]`,
/// `sideOffset={6}`; rows `min-h-7 rounded-lg px-2 py-1 gap-2 text-sm`.
const MENU_RADIUS_PX: f32 = 12.0;
const MENU_ROW_RADIUS_PX: f32 = 8.0;
const MENU_ROW_HEIGHT_PX: f32 = 28.0;
const MENU_MIN_WIDTH_PX: f32 = 160.0;
const MENU_SIDE_OFFSET_PX: f32 = 6.0;
/// How far the add menu stays from the window's edges.
const MENU_WINDOW_MARGIN_PX: f32 = 8.0;
/// Launcher rows (`RightPanelEmptyState`): `h-8` rows in a `max-w-xs` (320px) column.
const LAUNCHER_ROW_HEIGHT_PX: f32 = 32.0;
const LAUNCHER_MAX_WIDTH_PX: f32 = 320.0;
/// Menu row icons draw at 80% opacity (`[&>svg]:opacity-80`); disabled rows at 64%.
const MENU_ICON_OPACITY: f32 = 0.8;
const MENU_DISABLED_OPACITY: f32 = 0.64;
/// A button that opens a menu row's panel in a window, and its icon.
const MENU_WINDOW_BUTTON_WIDTH_PX: f32 = 32.0;
const MENU_WINDOW_ICON_PX: f32 = 14.0;
/// `MenuShortcut`: `text-xs font-medium`.
const MENU_SHORTCUT_FONT_PX: f32 = 12.0;

/// Renders a superheroicons 16/solid SVG tinted with `color`.
pub(crate) use conn_ui::icons::superhero_icon;

/// Human-readable label for a right-panel tab (Conn's `surfaceTitle` / menu labels).
#[must_use]
pub(crate) fn panel_tab_label<'a>(tab: &'a RightPanelTab, addons: &'a [PanelAddon]) -> &'a str {
    match tab {
        RightPanelTab::Files => "Files",
        RightPanelTab::Diff => "Diff",
        RightPanelTab::Terminal => "Terminal",
        RightPanelTab::Browser => "Browser",
        RightPanelTab::Database => "Database",
        RightPanelTab::Device => "Device",
        RightPanelTab::File => "File",
        RightPanelTab::Addon(id) => addons
            .iter()
            .find(|addon| addon.manifest.id == *id)
            .map_or(id.as_str(), |addon| addon.manifest.name.as_str()),
    }
}

/// The tab title of an open surface: a file's base name, else the surface label.
#[must_use]
pub(crate) fn surface_label(surface: &PanelSurface, addons: &[PanelAddon]) -> String {
    match surface {
        PanelSurface::Kind(tab) => panel_tab_label(tab, addons).to_owned(),
        PanelSurface::File(path) => PanelSurface::file_title(path).to_owned(),
        PanelSurface::Browser(_) => panel_tab_label(&RightPanelTab::Browser, addons).to_owned(),
        PanelSurface::OrbitDocument(document) => document.short_title(),
    }
}

/// The AX id segment of an open tab (`panel.tab.<slug>`): its label, or `browser.<id>` for a
/// browser tab, whose title changes with the page and may repeat.
#[must_use]
pub(crate) fn surface_ax_slug(id: &TabId, surface: &PanelSurface, label: &str) -> String {
    match surface {
        // Nothing but its identity tells one such file from another.
        PanelSurface::Kind(RightPanelTab::File) => format!("file.{}", id.as_str()),
        PanelSurface::Browser(id) => format!("browser.{id}"),
        PanelSurface::OrbitDocument(document) => {
            format!("orbit-document.{}.{}", document.project(), document.entry())
        }
        PanelSurface::Kind(RightPanelTab::Addon(id)) => format!("addon.{id}"),
        _ => label.to_ascii_lowercase().replace(' ', "-"),
    }
}

/// The tab icon of an open surface: a file's Pierre type icon, else the surface icon.
#[must_use]
pub(crate) fn surface_icon_path(
    surface: &PanelSurface,
    addons: &[PanelAddon],
    appearance: Appearance,
) -> &'static str {
    match surface {
        PanelSurface::Kind(tab) => panel_tab_icon_path(tab, addons),
        PanelSurface::File(path) => crate::file_icons::file_icon(path, appearance).asset,
        PanelSurface::Browser(_) => panel_tab_icon_path(&RightPanelTab::Browser, addons),
        PanelSurface::OrbitDocument(_) => panel_tab_icon_path(&RightPanelTab::Files, addons),
    }
}

/// The tab icon element: a Pierre icon in its own colours, else a glyph tinted with `color`.
fn surface_icon(asset: &'static str, color: Hsla) -> gpui_kit::AnyElement {
    if crate::file_icons::is_file_icon_asset(asset) {
        crate::file_icons::icon_img(asset, HEADER_ICON_PX).into_any_element()
    } else {
        superhero_icon(asset, HEADER_ICON_PX, color).into_any_element()
    }
}

/// Icon asset for a right-panel tab: superheroicons 16/solid through Conn's manifest
/// (`Globe` browser (globe with grid), `Database`, `TerminalSquare`,
/// `Files`, `FileDiff`, `Smartphone`); an add-on uses its manifest icon.
#[must_use]
pub(crate) fn panel_tab_icon_path(tab: &RightPanelTab, addons: &[PanelAddon]) -> &'static str {
    match tab {
        RightPanelTab::Files => "superhero/files.svg",
        RightPanelTab::Diff => "superhero/file-diff.svg",
        RightPanelTab::Terminal => "superhero/terminal-window.svg",
        RightPanelTab::Browser => "superhero/globe.svg",
        RightPanelTab::Database => "superhero/database.svg",
        RightPanelTab::Device => "superhero/phone.svg",
        RightPanelTab::File => "superhero/file.svg",
        RightPanelTab::Addon(id) => addons
            .iter()
            .find(|addon| addon.manifest.id == *id)
            .map_or(DEFAULT_ADDON_ICON, PanelAddon::icon_path),
    }
}

/// One row of the surface list: the `+` menu and the empty-panel launcher draw the same rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PanelMenuItem {
    pub(crate) tab: RightPanelTab,
    pub(crate) label: String,
    pub(crate) icon: &'static str,
    pub(crate) shortcut: &'static str,
    /// Offered as enabled; the rest show dimmed, as in Conn.
    pub(crate) available: bool,
}

impl PanelMenuItem {
    /// The AX identifier suffix: `Pull request` -> `pull-request`, add-ons -> `addon.<id>`.
    fn slug(&self) -> String {
        match &self.tab {
            RightPanelTab::Addon(id) => format!("addon.{id}"),
            _ => self.label.to_ascii_lowercase().replace(' ', "-"),
        }
    }

    /// Stable GPUI element id and hover group for the `+` menu row.
    /// Built-in rows keep `right-panel-add-{label}` (unique by variant); add-on rows use
    /// their canonical `slug()` (`addon.<id>`) so panels sharing a display label never collide.
    #[must_use]
    pub(crate) fn add_menu_element_id(&self) -> String {
        match &self.tab {
            RightPanelTab::Addon(_) => format!("right-panel-add-{}", self.slug()),
            _ => format!("right-panel-add-{}", self.label),
        }
    }
}

/// Builds the `+` menu row click callback for an enabled `item` (or `None` when disabled).
fn add_menu_row_on_click<W: 'static, A: 'static>(
    item: &PanelMenuItem,
    on_add_tab: Rc<dyn Fn(RightPanelTab, &mut W, &mut A)>,
) -> Option<impl Fn(&mut W, &mut A) + 'static> {
    if !item.available {
        return None;
    }
    let tab = item.tab.clone();
    Some(move |window: &mut W, cx: &mut A| {
        on_add_tab(tab.clone(), window, cx);
    })
}

/// Builds the launcher row click callback for an enabled `item` (or `None` when disabled).
fn launcher_row_on_click<W: 'static, A: 'static>(
    item: &PanelMenuItem,
    on_add_tab: Rc<dyn Fn(RightPanelTab, &mut W, &mut A)>,
) -> Option<impl Fn(&mut W, &mut A) + 'static> {
    if !item.available {
        return None;
    }
    let tab = item.tab.clone();
    Some(move |window: &mut W, cx: &mut A| {
        on_add_tab(tab.clone(), window, cx);
    })
}

/// The built-in surfaces in Conn's order (`RightPanelTab::MENU_ORDER`), followed by installed
/// add-on panels, the single source for the `+` menu and the launcher.
#[must_use]
pub(crate) fn panel_menu_items(
    available_tabs: &[RightPanelTab],
    addons: &[PanelAddon],
    has_project: bool,
) -> Vec<PanelMenuItem> {
    let mut items: Vec<PanelMenuItem> = RightPanelTab::MENU_ORDER
        .into_iter()
        .filter(|tab| super::is_tab_enabled(tab) && !super::tab_hidden_by_profile(tab, addons))
        .map(|tab| {
            let shortcut = tab.menu_shortcut();
            let label = panel_tab_label(&tab, addons).to_owned();
            let icon = panel_tab_icon_path(&tab, addons);
            let available = available_tabs.contains(&tab);
            PanelMenuItem {
                tab,
                label,
                icon,
                shortcut,
                available,
            }
        })
        .collect();

    // Installed add-ons follow as catalog rows, each once. The API, MCP, Linked items and Mission
    // Control add-ons keep their `R`, `I`, `L` and `K` shortcuts (`RightPanelTab::menu_shortcut`).
    for addon in addons {
        if addon.is_hidden() || (!has_project && addon.manifest.needs_project) {
            continue;
        }
        let tab = RightPanelTab::Addon(addon.manifest.id.clone());
        let available = available_tabs.contains(&tab);
        let shortcut = tab.menu_shortcut();
        items.push(PanelMenuItem {
            tab,
            label: addon.manifest.name.clone(),
            icon: addon.icon_path(),
            shortcut,
            available,
        });
    }

    items
}

/// Route / Orbit-instance switcher state for an active external web-panel add-on.
pub(crate) struct PanelRouteSwitcher<'a> {
    pub(crate) panel_id: &'a str,
    pub(crate) active_url: &'a str,
    pub(crate) default_url: Option<&'a str>,
    pub(crate) is_preview: bool,
    pub(crate) orbit_project: Option<&'a str>,
    pub(crate) instances: &'a [conn_desktop::orbit::OrbitInstanceRoute],
    pub(crate) menu_open: bool,
    pub(crate) on_toggle_menu: Rc<dyn Fn(&mut Window, &mut App)>,
    pub(crate) on_select_route: Rc<dyn Fn(Option<String>, &mut Window, &mut App)>,
    pub(crate) on_reload: Rc<dyn Fn(&mut Window, &mut App)>,
}

/// Where the tab bar is scrolled to. It is the one place that scrolls the bar to the open tab.
#[derive(Clone, Debug, Default)]
pub(crate) struct TabBarScroll {
    handle: ScrollHandle,
    /// The bar as it was when it last settled on the open tab.
    settled: Rc<RefCell<Option<TabBar>>>,
}

/// What the open tab's place in the bar depends on.
#[derive(Clone, Debug, PartialEq)]
struct TabBar {
    open: Option<TabId>,
    tabs: Vec<(TabId, SharedString)>,
    width: Pixels,
    /// The header's width. Its controls can take up a change of it, so that the bar keeps its own.
    header: Option<f32>,
}

impl TabBarScroll {
    /// Brings the open tab whole into view when it, the tabs or the bar's width changed since the
    /// last time. Otherwise the bar stays where it was scrolled by hand. Call it before the bar is
    /// placed in the same frame: `bounds` are the bar's, and `tab` the open tab's as laid out,
    /// without the scrolling.
    fn settle(&self, bar: TabBar, bounds: Bounds<Pixels>, tab: Option<Bounds<Pixels>>) {
        let mut settled = self.settled.borrow_mut();
        if settled.as_ref() == Some(&bar) {
            return;
        }
        let place = bar
            .tabs
            .iter()
            .position(|(id, _)| Some(id) == bar.open.as_ref());
        // Pages retitle their tabs by themselves, which leaves a bar scrolled away alone.
        let retitled = settled
            .as_ref()
            .is_some_and(|before| before.differs_only_in_titles(&bar));
        let away = retitled && !place.is_some_and(|place| self.shows_whole(place));
        if let Some(tab) = tab.filter(|_| !away) {
            let mut offset = self.handle.offset();
            let (start, end) = (bounds.left() - tab.left(), bounds.right() - tab.right());
            // A tab wider than the bar shows its start.
            offset.x = offset.x.min(end).max(start);
            self.handle.set_offset(offset);
        }
        *settled = Some(bar);
    }

    /// Whether the tab at `place` was whole in view in the last frame.
    fn shows_whole(&self, place: usize) -> bool {
        let (bar, scrolled) = (self.handle.bounds(), self.handle.offset().x);
        // Offsets are rounded to hundredths of a pixel.
        let slack = px(0.02);
        self.handle.bounds_for_item(place).is_some_and(|tab| {
            tab.left() + scrolled >= bar.left() - slack
                && tab.right() + scrolled <= bar.right() + slack
        })
    }
}

/// The open tab. It tells where it is laid out, for [`TabBarScroll::settle`].
struct OpenTab {
    tab: AnyElement,
    layout: Rc<Cell<Option<LayoutId>>>,
}

impl IntoElement for OpenTab {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for OpenTab {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let layout = self.tab.request_layout(window, cx);
        self.layout.set(Some(layout));
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.tab.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.tab.paint(window, cx);
    }
}

impl TabBar {
    /// The bar's own width follows the open tab's title in a narrow header.
    fn differs_only_in_titles(&self, other: &Self) -> bool {
        self.open == other.open
            && self.header == other.header
            && self.tabs != other.tabs
            && self.tabs.len() == other.tabs.len()
            && self.tabs.iter().zip(&other.tabs).all(|(a, b)| a.0 == b.0)
    }
}

/// How the header's controls stand, so that the open tab always fits whole beside them.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HeaderFit {
    pad_start: f32,
    pad_end: f32,
    gap: f32,
    button: f32,
    route: RouteFit,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RouteFit {
    /// The route in words, at most this wide.
    Label(f32),
    /// Only its icon, as wide as the other controls.
    Icon,
}

impl HeaderFit {
    /// As designed, with room for everything.
    const ROOMY: Self = Self {
        pad_start: HEADER_PAD_START_PX,
        pad_end: HEADER_PAD_END_PX,
        gap: HEADER_GAP_PX,
        button: LAYOUT_BUTTON_SIZE_PX,
        route: RouteFit::Label(ROUTE_MAX_WIDTH_PX),
    };
    /// Everything as close as it gets: 24px controls without gaps, 4px from the header's ends.
    const TIGHT: Self = Self {
        pad_start: 4.0,
        pad_end: 4.0,
        gap: 0.0,
        button: ADD_BUTTON_SIZE_PX,
        route: RouteFit::Icon,
    };

    /// The fit for a header `width` wide whose open tab is `tab` wide. The route gives way first,
    /// then the gaps and the buttons.
    fn for_width(width: f32, tab: f32, route: bool, leading_edge: bool) -> Self {
        let roomy = Self::ROOMY;
        let leading = if leading_edge {
            crate::shell::MACOS_TRAFFIC_LIGHTS_INSET_PX - roomy.pad_start
                + 2.0 * (roomy.button + roomy.gap)
        } else {
            0.0
        };
        let taken = leading
            + roomy.pad_start
            + tab
            + roomy.gap
            + ADD_BUTTON_SIZE_PX
            + roomy.gap
            + 2.0 * roomy.button
            + roomy.gap
            + roomy.pad_end;
        let left = width - taken;
        if !route {
            return if left >= 0.0 { roomy } else { Self::TIGHT };
        }
        let left = left - roomy.gap;
        if left < ROUTE_MIN_WIDTH_PX {
            return Self::TIGHT;
        }
        Self {
            route: RouteFit::Label(left.min(ROUTE_MAX_WIDTH_PX)),
            ..roomy
        }
    }
}

/// How wide the tab titled `title` is.
fn tab_width(title: &str, window: &Window) -> f32 {
    let run = TextRun {
        font: gpui_kit::font(crate::shell::UI_FONT),
        ..TextRun::default()
    };
    let title =
        conn_ui::text::shape_single_line(window, title.to_owned(), px(TAB_FONT_SIZE_PX), run, None);
    let title = f32::from(title.width).ceil();
    (2.0 * TAB_PAD_PX + TAB_CLOSE_SLOT_PX + TAB_GAP_PX + title).min(TAB_MAX_WIDTH_PX)
}

/// State passed to [`render_panel_header`].
pub(crate) struct PanelHeaderProps<'a> {
    pub(crate) open_tabs: &'a [(TabId, PanelSurface)],
    /// Each open browser tab's title (`surfaceTitle`).
    pub(crate) browser_titles: &'a [(conn_state::BrowserTabId, String)],
    pub(crate) active_tab: Option<&'a TabId>,
    pub(crate) tab_bar: &'a TabBarScroll,
    /// The header's width, with the window that measures the open tab for it. Without one the
    /// header has all the room it wants.
    pub(crate) room: Option<(f32, &'a Window)>,
    pub(crate) maximized: bool,
    /// The panel is maximized while the sidebar is collapsed, so the header owns the window's
    /// top-left corner: it clears the macOS traffic lights (`90px`) and shows the `PanelLeft`
    /// sidebar reopen button, as Conn's chat header does.
    pub(crate) owns_window_leading_edge: bool,
    pub(crate) panel_open: bool,
    pub(crate) add_menu_open: bool,
    /// Told where the add menu and its "+" are, for a root that closes it for a press beside them.
    pub(crate) add_menu_place: &'a MenuPlace,
    /// Surfaces the add menu offers as enabled; the rest show dimmed, as in Conn.
    pub(crate) available_tabs: &'a [RightPanelTab],
    /// Discovered web-panel add-ons offered in the add menu and used for add-on tab labels/icons.
    pub(crate) addons: &'a [PanelAddon],
    /// The thread has a project. Without one the add menu and launcher leave out the add-ons
    /// that need one (`needsProject`) instead of dimming them. Every built-in surface, Files
    /// included, is listed either way.
    pub(crate) has_project: bool,
    /// The machine the shown thread's terminal runs on; the Terminal tab reads `Terminal · name`.
    pub(crate) terminal_machine: Option<&'a str>,
    /// Optional route / Orbit instance switcher shown when an external web-panel add-on is active.
    pub(crate) route_switcher: Option<PanelRouteSwitcher<'a>>,
    pub(crate) tokens: &'a Tokens,
}

/// Callbacks emitted by [`render_panel_header`].
#[derive(Clone)]
pub(crate) struct PanelHeaderCallbacks {
    pub(crate) on_select_tab: Rc<dyn Fn(TabId, &mut Window, &mut App)>,
    pub(crate) on_close_tab: Option<Rc<dyn Fn(TabId, &mut Window, &mut App)>>,
    /// A tab was dropped on another one, whose place it takes.
    pub(crate) on_move_tab: Rc<dyn Fn(TabId, TabId, &mut Window, &mut App)>,
    pub(crate) on_toggle_add_menu: Rc<dyn Fn(&mut Window, &mut App)>,
    /// Closes the add menu, open or not.
    pub(crate) on_dismiss_add_menu: Rc<dyn Fn(&mut Window, &mut App)>,
    pub(crate) on_add_tab: Rc<dyn Fn(RightPanelTab, &mut Window, &mut App)>,
    pub(crate) on_toggle_maximize: Rc<dyn Fn(&mut Window, &mut App)>,
    pub(crate) on_toggle_panel: Rc<dyn Fn(&mut Window, &mut App)>,
    /// Reopens the sidebar (shown only when [`PanelHeaderProps::owns_window_leading_edge`]).
    pub(crate) on_open_sidebar: Rc<dyn Fn(&mut Window, &mut App)>,
    /// Opens Settings (shown beside Show sidebar when [`PanelHeaderProps::owns_window_leading_edge`]).
    pub(crate) on_open_settings: Rc<dyn Fn(&mut Window, &mut App)>,
}

/// A tab dragged along the strip, and what follows the pointer.
#[derive(Clone)]
struct TabDrag {
    id: TabId,
    label: SharedString,
    text: Hsla,
    fill: Hsla,
}

impl Render for TabDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        div()
            .max_w(px(TAB_MAX_WIDTH_PX))
            .px(px(8.0))
            .rounded(px(TAB_RADIUS_PX))
            .bg(self.fill)
            .text_color(self.text)
            .text_size(px(TAB_FONT_SIZE_PX))
            .line_height(px(TAB_LINE_HEIGHT_PX))
            .truncate()
            .child(self.label.clone())
    }
}

/// What the header offers to open in windows of their own.
pub(crate) struct HeaderWindows {
    /// A right click on a tab, at this place in the window.
    pub(crate) on_tab_menu: Rc<dyn Fn(TabId, Point<Pixels>, &mut Window, &mut App)>,
    pub(crate) add_menu: AddMenuWindows,
}

/// The buttons at the end of the add menu's rows.
#[derive(Clone)]
pub(crate) struct AddMenuWindows {
    /// The window used last, and the name of the panel that shows there.
    pub(crate) last: Option<(WindowGroupId, SharedString)>,
    pub(crate) on_open: Rc<dyn Fn(RightPanelTab, WindowTarget, &mut Window, &mut App)>,
}

/// Which window a panel opens in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WindowTarget {
    New,
    Group(WindowGroupId),
}

/// The words of a control that opens a panel in the window where `name` shows.
#[must_use]
pub(crate) fn open_in_window_label(name: &str) -> String {
    format!("Open in {name} window")
}

/// The words of a control that opens a panel in a window of its own.
pub(crate) const OPEN_IN_NEW_WINDOW: &str = "Open in new window";
pub(crate) const NEW_WINDOW_ICON: &str = "superhero/picture-in-picture.svg";
pub(crate) const WINDOW_ICON: &str = "superhero/layout.svg";

/// How a strip of tabs looks: over a thread, or in a window of its own.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StripLook {
    pub(crate) radius: f32,
    pub(crate) add_button: f32,
    /// From the "+" to its menu.
    pub(crate) menu_gap: f32,
    /// The open tab's and a hovered one's text.
    pub(crate) fg: Hsla,
    pub(crate) muted: Hsla,
    /// The open tab's and a hovered one's shape.
    pub(crate) fill: Hsla,
    pub(crate) add_hover: Hsla,
    pub(crate) close_hover: Hsla,
}

/// One tab as a strip draws it.
#[derive(Clone, Debug)]
pub(crate) struct StripTab {
    pub(crate) id: TabId,
    pub(crate) label: SharedString,
    pub(crate) ax_slug: String,
    pub(crate) icon: &'static str,
}

/// A row of tabs that scrolls sideways, with the open one in view.
pub(crate) struct TabStrip<'a> {
    pub(crate) tabs: Vec<StripTab>,
    pub(crate) active: Option<&'a TabId>,
    pub(crate) scroll: &'a TabBarScroll,
    /// The width of the header the strip is in, when it gives way to the strip.
    pub(crate) header: Option<f32>,
    pub(crate) label: &'static str,
    /// A single tab is the window's title: it stands where a tab does, without a shape, a cross or
    /// a menu, and moves the window.
    pub(crate) sole_is_title: bool,
    pub(crate) look: StripLook,
}

pub(crate) struct TabStripCallbacks {
    pub(crate) on_select: Rc<dyn Fn(TabId, &mut Window, &mut App)>,
    pub(crate) on_close: Option<Rc<dyn Fn(TabId, &mut Window, &mut App)>>,
    /// A tab was dropped on another one, whose place it takes.
    pub(crate) on_move: Rc<dyn Fn(TabId, TabId, &mut Window, &mut App)>,
    pub(crate) on_menu: Option<Rc<dyn Fn(TabId, Point<Pixels>, &mut Window, &mut App)>>,
}

/// Renders a [`TabStrip`]: over a thread, and in a window of its own.
pub(crate) fn render_tab_strip(
    strip: TabStrip<'_>,
    callbacks: TabStripCallbacks,
) -> impl IntoElement {
    let StripLook {
        radius,
        fg,
        muted,
        fill,
        close_hover,
        ..
    } = strip.look;
    let mut tab_strip = h_flex()
        .id("right-panel-tab-strip")
        .a11y(gpui_kit::Role::TabList, "panel.tabs", strip.label)
        .test_support()
        .min_w_0()
        .flex_shrink(1.0)
        .h_full()
        .items_center()
        .gap(px(4.0))
        .overflow_x_scroll()
        .track_scroll(&strip.scroll.handle);
    let mut titles = Vec::with_capacity(strip.tabs.len());
    let open_layout = Rc::new(Cell::new(None));

    let sole = strip.sole_is_title && strip.tabs.len() == 1;
    for (idx, tab) in strip.tabs.into_iter().enumerate() {
        let StripTab {
            id,
            label,
            ax_slug,
            icon: icon_path,
        } = tab;
        let active = Some(&id) == strip.active;
        let text_color = if active { fg } else { muted };
        titles.push((id.clone(), label.clone()));
        if sole {
            tab_strip = tab_strip.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "right-panel-tab-{idx}-{ax_slug}"
                    )))
                    .test_support()
                    .a11y_tab(format!("panel.tab.{ax_slug}"), label.clone(), true)
                    .h(px(TAB_HEIGHT_PX))
                    .max_w(px(TAB_MAX_WIDTH_PX))
                    .flex_shrink_0()
                    .px(px(TAB_PAD_PX))
                    .gap(px(TAB_GAP_PX))
                    .items_center()
                    .text_size(px(TAB_FONT_SIZE_PX))
                    .line_height(px(TAB_LINE_HEIGHT_PX))
                    .text_color(fg)
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .size(px(TAB_CLOSE_SLOT_PX))
                            .items_center()
                            .justify_center()
                            .child(surface_icon(icon_path, fg)),
                    )
                    .child(div().min_w_0().truncate().child(label)),
            );
            continue;
        }
        let group = SharedString::from(format!("right-panel-tab-group-{idx}"));
        let on_select = callbacks.on_select.clone();
        let on_close_middle = callbacks.on_close.clone();
        let on_close = callbacks.on_close.clone();

        // `PanelTabCloseButton`: the surface icon, swapped for an `X` while the tab is hovered.
        let close_slot = div()
            .id(SharedString::from(format!("right-panel-tab-close-{idx}")))
            .test_support()
            .a11y_button(format!("panel.tab.{ax_slug}.close"), format!("Close {label}"))
            .relative()
            .flex()
            .flex_shrink_0()
            .size(px(TAB_CLOSE_SLOT_PX))
            .items_center()
            .justify_center()
            .rounded(px(TAB_CLOSE_SLOT_RADIUS_PX))
            .cursor_pointer()
            .hover(move |s| s.bg(close_hover))
            .on_mouse_down(MouseButton::Left, {
                let id = id.clone();
                move |_, window, cx| {
                    cx.stop_propagation();
                    if let Some(close) = &on_close {
                        close(id.clone(), window, cx);
                    }
                }
            })
            // Both glyphs are laid out, stacked; hover only flips visibility. (A hover style
            // that changes `display` would skip prepaint for the newly shown element.)
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .group_hover(group.clone(), |s| s.invisible())
                    .child(surface_icon(icon_path, text_color)),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .invisible()
                    .group_hover(group.clone(), |s| s.visible())
                    .child(superhero_icon("superhero/close.svg", HEADER_ICON_PX, fg)),
            );

        let tab_ax_id = SharedString::from(format!("panel.tab.{ax_slug}"));
        let tab_el = h_flex()
            .id(SharedString::from(format!(
                "right-panel-tab-{idx}-{ax_slug}"
            )))
            .test_support()
            .a11y_tab(tab_ax_id, label.clone(), active)
            .group(group)
            .h(px(TAB_HEIGHT_PX))
            .max_w(px(TAB_MAX_WIDTH_PX))
            .flex_shrink_0()
            .px(px(TAB_PAD_PX))
            .gap(px(TAB_GAP_PX))
            .items_center()
            .rounded(px(radius))
            .cursor_pointer()
            .text_size(px(TAB_FONT_SIZE_PX))
            .line_height(px(TAB_LINE_HEIGHT_PX))
            .text_color(text_color)
            .when(active, |el| el.bg(fill))
            .when(!active, |el| el.hover(move |s| s.bg(fill).text_color(fg)))
            .on_mouse_down(MouseButton::Left, {
                let id = id.clone();
                move |_, window, cx| {
                    cx.stop_propagation();
                    on_select(id.clone(), window, cx);
                }
            })
            .on_mouse_down(MouseButton::Middle, {
                let id = id.clone();
                move |_, window, cx| {
                    if let Some(close) = &on_close_middle {
                        close(id.clone(), window, cx);
                    }
                }
            })
            .when_some(callbacks.on_menu.clone(), |el, on_menu| {
                let id = id.clone();
                el.on_mouse_down(MouseButton::Right, move |event, window, cx| {
                    cx.stop_propagation();
                    on_menu(id.clone(), event.position, window, cx);
                })
            })
            .on_drag(
                TabDrag {
                    id: id.clone(),
                    label: label.clone(),
                    text: fg,
                    fill,
                },
                |drag, _, _, cx| cx.new(|_| drag.clone()),
            )
            .drag_over::<TabDrag>(move |style, _, _, _| style.bg(fill))
            .on_drop({
                let (id, on_move) = (id.clone(), callbacks.on_move.clone());
                move |drag: &TabDrag, window, cx| {
                    on_move(drag.id.clone(), id.clone(), window, cx);
                }
            })
            .child(close_slot)
            .child(div().min_w_0().truncate().child(label));

        tab_strip = tab_strip.child(if active {
            let (tab, layout) = (tab_el.into_any_element(), open_layout.clone());
            OpenTab { tab, layout }.into_any_element()
        } else {
            tab_el.into_any_element()
        });
    }

    // Placed before the strip and as wide, so the strip scrolls in the frame that changed it.
    let settle = {
        let (tab_bar, open) = (strip.scroll.clone(), strip.active.cloned());
        let header = strip.header;
        canvas(
            move |bounds, window, _| {
                let bar = TabBar {
                    open,
                    tabs: titles,
                    width: bounds.size.width,
                    header,
                };
                let tab = open_layout.get().map(|id| window.layout_bounds(id));
                tab_bar.settle(bar, bounds, tab);
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
    };
    h_flex()
        .relative()
        .min_w_0()
        .flex_shrink(1.0)
        .h_full()
        .child(settle)
        .child(tab_strip)
}

/// The "+" after a strip's tabs, with its `menu` while that is open.
pub(crate) fn render_add_button(
    look: StripLook,
    label: &'static str,
    tooltip: Option<&Tokens>,
    on_toggle: Rc<dyn Fn(&mut Window, &mut App)>,
    menu: Option<AnyElement>,
) -> impl IntoElement {
    let open = menu.is_some();
    let StripLook {
        fill, add_hover, ..
    } = look;
    let button = div()
        .id("right-panel-add-btn")
        .test_support()
        .a11y_button("panel.add-tab", label)
        .aria_expanded(open)
        .size(px(look.add_button))
        .rounded(px(look.radius))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .when(open, |el| el.bg(fill))
        .hover(move |s| s.bg(add_hover))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_toggle(window, cx);
        })
        .child(superhero_icon(
            "superhero/add.svg",
            HEADER_ICON_PX,
            if open { look.fg } else { look.muted },
        ));
    let button = match tooltip {
        Some(tokens) => button.conn_tooltip(label, tokens),
        None => button,
    };
    div()
        .relative()
        .flex_shrink_0()
        .child(button)
        .children(menu)
}

/// Renders Conn's 44px right-panel glass header: open tabs, `+` add-panel launcher with
/// `dropdown-glass` menu, and far-right maximize and close/toggle buttons.
pub(crate) fn render_panel_header(
    props: PanelHeaderProps<'_>,
    callbacks: PanelHeaderCallbacks,
) -> impl IntoElement {
    render_panel_header_with(props, callbacks, None)
}

/// [`render_panel_header`], with what its tabs and its add menu open in windows of their own.
pub(crate) fn render_panel_header_with(
    props: PanelHeaderProps<'_>,
    callbacks: PanelHeaderCallbacks,
    windows: Option<HeaderWindows>,
) -> impl IntoElement {
    let fg = to_hsla(props.tokens.foreground);
    let muted = to_hsla(muted_on_outer_shell(
        props.tokens,
        props.tokens.muted_foreground,
    ));
    let highlight = to_hsla(props.tokens.shell_highlight);

    let look = StripLook {
        radius: TAB_RADIUS_PX,
        add_button: ADD_BUTTON_SIZE_PX,
        menu_gap: MENU_SIDE_OFFSET_PX,
        fg,
        muted,
        fill: highlight,
        add_hover: highlight,
        close_hover: to_hsla(props.tokens.muted),
    };
    let tabs: Vec<StripTab> = props
        .open_tabs
        .iter()
        .map(|(id, tab)| {
            let base_label = match tab {
                PanelSurface::Browser(id) => props
                    .browser_titles
                    .iter()
                    .find(|(tab_id, _)| tab_id == id)
                    .map_or_else(
                        || surface_label(tab, props.addons),
                        |(_, title)| title.clone(),
                    ),
                _ => surface_label(tab, props.addons),
            };
            // The AX id stays `terminal`; only the title names the machine.
            let ax_slug = surface_ax_slug(id, tab, &base_label);
            let label = match tab {
                PanelSurface::Kind(RightPanelTab::Terminal) => {
                    super::terminal_target::header_title(&base_label, props.terminal_machine)
                }
                _ => base_label,
            };
            StripTab {
                id: id.clone(),
                label: label.into(),
                ax_slug,
                icon: surface_icon_path(tab, props.addons, props.tokens.appearance),
            }
        })
        .collect();
    let open_title = tabs
        .iter()
        .find(|tab| Some(&tab.id) == props.active_tab)
        .map(|tab| tab.label.clone());
    let fit = match (props.room, open_title) {
        (Some((width, window)), Some(title)) => HeaderFit::for_width(
            width,
            tab_width(&title, window),
            props.route_switcher.is_some(),
            props.owns_window_leading_edge,
        ),
        _ => HeaderFit::ROOMY,
    };

    let tab_strip = render_tab_strip(
        TabStrip {
            tabs,
            active: props.active_tab,
            scroll: props.tab_bar,
            header: props.room.map(|(width, _)| width),
            label: "Right panel tabs",
            sole_is_title: false,
            look,
        },
        TabStripCallbacks {
            on_select: callbacks.on_select_tab,
            on_close: callbacks.on_close_tab,
            on_move: callbacks.on_move_tab,
            on_menu: windows.as_ref().map(|windows| windows.on_tab_menu.clone()),
        },
    );

    // Trailing `+` trigger and anchored `dropdown-glass` add-panel menu.
    let add_menu = props.add_menu_open.then(|| {
        render_add_menu(AddMenu {
            tokens: props.tokens,
            items: panel_menu_items(props.available_tabs, props.addons, props.has_project),
            addons: props.addons,
            window_height: props.room.map(|(_, window)| window.viewport_size().height),
            place: Some(props.add_menu_place.clone()),
            top: look.add_button + look.menu_gap,
            on_add_tab: callbacks.on_add_tab,
            on_dismiss: callbacks.on_dismiss_add_menu,
            windows: windows.map(|windows| windows.add_menu),
        })
        .into_any_element()
    });
    let add_anchor = props.add_menu_place.trigger(render_add_button(
        look,
        "Add panel tab",
        None,
        callbacks.on_toggle_add_menu,
        add_menu,
    ));

    let mut left_strip = h_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .items_center()
        .gap(px(fit.gap));
    if props.owns_window_leading_edge {
        // `AppSidebarLayout.tsx`: the `28x28` `PanelLeft` reopen button at `x = 90px`,
        // followed by `Settings` (`28x28`, `4px` gap -> `x = 122px`).
        let on_open_sidebar = callbacks.on_open_sidebar.clone();
        let on_open_settings = callbacks.on_open_settings.clone();
        let sidebar_hover = to_hsla(props.tokens.sidebar_row_hover);
        left_strip = left_strip
            .child(
                div()
                    .id("right-panel-open-sidebar")
                    .test_support()
                    .a11y_button("panel.open-sidebar", "Show sidebar")
                    .aria_keyshortcuts("Meta+B")
                    .size(px(LAYOUT_BUTTON_SIZE_PX))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .rounded(px(TAB_RADIUS_PX))
                    .cursor_pointer()
                    .hover(move |s| s.bg(sidebar_hover))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        on_open_sidebar(window, cx);
                    })
                    .conn_tooltip("Show sidebar (⌘B)", props.tokens)
                    .child(crate::icons::chrome(
                        gpui_kit::assets::IconName::PanelLeft,
                        muted,
                    )),
            )
            .child(
                div()
                    .id("right-panel-open-settings")
                    .test_support()
                    .a11y_button("panel.settings", "Open settings")
                    .aria_keyshortcuts("Meta+,")
                    .size(px(LAYOUT_BUTTON_SIZE_PX))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .rounded(px(TAB_RADIUS_PX))
                    .cursor_pointer()
                    .hover(move |s| s.bg(sidebar_hover))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        on_open_settings(window, cx);
                    })
                    .conn_tooltip("Settings (⌘,)", props.tokens)
                    .child(crate::icons::chrome(
                        gpui_kit::assets::IconName::Settings,
                        muted,
                    )),
            );
    }
    let left_strip = left_strip.child(tab_strip).child(add_anchor);

    // Far-right layout controls: maximize/restore and close/toggle right panel.
    let max_icon = if props.maximized {
        "superhero/minimize.svg"
    } else {
        "superhero/maximize.svg"
    };
    let on_max = callbacks.on_toggle_maximize;
    let on_toggle = callbacks.on_toggle_panel;

    let mut right_controls = h_flex()
        .flex_shrink_0()
        .h_full()
        .items_center()
        .gap(px(fit.gap));

    if let Some(switcher) = props.route_switcher {
        right_controls =
            right_controls.child(render_route_switcher(switcher, fit.route, props.tokens));
    }

    let right_controls = right_controls
        .child(header_icon_toggle(
            "right-panel-maximize-btn",
            "panel.maximize",
            if props.maximized {
                "Restore right panel"
            } else {
                "Maximize right panel"
            },
            max_icon,
            fit.button,
            props.maximized,
            fg,
            muted,
            highlight,
            on_max,
        ))
        .child(header_icon_toggle(
            "right-panel-toggle-btn",
            "panel.toggle",
            "Toggle right panel",
            "superhero/sidebar-right.svg",
            fit.button,
            props.panel_open,
            fg,
            muted,
            highlight,
            on_toggle,
        ));

    let bar = h_flex()
        .id("right-panel-header-bar")
        .a11y(
            gpui_kit::Role::Toolbar,
            "panel.header",
            "Right panel header",
        )
        .w_full()
        .h(px(HEADER_HEIGHT_PX))
        .flex_shrink_0()
        .pl(px(if props.owns_window_leading_edge {
            crate::shell::MACOS_TRAFFIC_LIGHTS_INSET_PX
        } else {
            fit.pad_start
        }))
        .pr(px(fit.pad_end))
        .items_center()
        .gap(px(fit.gap));
    window_drag_area(bar)
        .child(left_strip)
        .child(right_controls)
}

fn compact_route_host(raw_url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(raw_url)
        && let Some(host) = parsed.host_str()
    {
        return match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
    }
    raw_url
        .strip_prefix("https://")
        .or_else(|| raw_url.strip_prefix("http://"))
        .unwrap_or(raw_url)
        .trim_end_matches('/')
        .to_owned()
}

fn route_pill_label(switcher: &PanelRouteSwitcher<'_>) -> String {
    if let Some(matched) = switcher
        .instances
        .iter()
        .find(|inst| inst.url.trim() == switcher.active_url.trim())
    {
        return matched.name.clone();
    }
    if !switcher.is_preview && switcher.orbit_project.is_some() {
        return "default".to_owned();
    }
    compact_route_host(switcher.active_url)
}

fn render_route_switcher(
    switcher: PanelRouteSwitcher<'_>,
    fit: RouteFit,
    tokens: &Tokens,
) -> impl IntoElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let highlight = to_hsla(tokens.shell_highlight);
    let warning = to_hsla(tokens.warning);
    let accent = to_hsla(tokens.accent);
    let pill_label = route_pill_label(&switcher);
    let tooltip = if switcher.is_preview {
        format!("Preview route: {} (click to switch)", switcher.active_url)
    } else {
        format!("Route: {} (click to switch)", switcher.active_url)
    };
    let on_toggle = switcher.on_toggle_menu.clone();
    // The trigger stands on the outer shell, its menu on a surface of its own.
    let trigger_muted = to_hsla(muted_on_outer_shell(tokens, tokens.muted_foreground));
    let trigger_color = if switcher.is_preview || switcher.menu_open {
        fg
    } else {
        trigger_muted
    };

    let trigger = h_flex()
        .id(SharedString::from(format!(
            "right-panel-route-btn-{}",
            switcher.panel_id
        )))
        .test_support()
        .a11y_button(
            format!("panel.route.{}", switcher.panel_id),
            format!("Panel route: {pill_label}"),
        )
        .aria_expanded(switcher.menu_open)
        .h(px(ADD_BUTTON_SIZE_PX))
        .map(|el| match fit {
            RouteFit::Label(width) => el.max_w(px(width)).px(px(7.0)).gap(px(5.0)),
            RouteFit::Icon => el.w(px(ADD_BUTTON_SIZE_PX)).justify_center(),
        })
        .items_center()
        .rounded(px(TAB_RADIUS_PX))
        .cursor_pointer()
        .text_size(px(12.0))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(trigger_color)
        .when(switcher.is_preview, |el| {
            el.bg(to_hsla(tokens.warning.with_alpha(0.14)))
                .border_1()
                .border_color(to_hsla(tokens.warning.with_alpha(0.32)))
        })
        .when(!switcher.is_preview && switcher.menu_open, |el| {
            el.bg(highlight)
        })
        .hover(move |s| s.bg(highlight).text_color(fg))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_toggle(window, cx);
        })
        .conn_tooltip(tooltip, tokens)
        .child(if switcher.is_preview {
            div()
                .size(px(6.0))
                .flex_shrink_0()
                .rounded(px(99.0))
                .bg(warning)
                .into_any_element()
        } else {
            superhero_icon("superhero/globe.svg", 12.0, trigger_muted).into_any_element()
        })
        .when(matches!(fit, RouteFit::Label(_)), |el| {
            el.child(div().min_w_0().truncate().child(pill_label))
        });

    let mut anchor = div().relative().flex_shrink_0().child(trigger);
    if !switcher.menu_open {
        return anchor;
    }

    let overlay_bg = to_hsla(tokens.popover);
    let glass_border = to_hsla(tokens.foreground.with_alpha(0.08));
    let divider_color = to_hsla(tokens.shell_divider);
    let menu_highlight = crate::sidebar::thread_menu::MenuHighlight::new(tokens);
    let shadow = dropdown_glass_shadow(tokens);

    let heading = match switcher.orbit_project {
        Some(slug) => format!("Orbit · {slug}"),
        None => "Panel route".to_owned(),
    };

    let mut list = div()
        .id("right-panel-route-menu")
        .test_support()
        .a11y(
            gpui_kit::Role::Menu,
            "panel.route-menu",
            "Switch panel route",
        )
        .flex()
        .flex_col()
        .min_w(px(240.0))
        .max_w(px(320.0))
        .p(px(4.0))
        .rounded(px(MENU_RADIUS_PX))
        .bg(overlay_bg)
        .border_1()
        .border_color(glass_border)
        .shadow(vec![shadow])
        .floating_surface()
        .dismissed_by_press_on_sheet({
            let on_dismiss = switcher.on_toggle_menu.clone();
            move |window, cx| on_dismiss(window, cx)
        })
        .child(
            div()
                .px(px(8.0))
                .py(px(4.0))
                .text_size(px(11.0))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(muted)
                .child(heading),
        );

    let active_trimmed = switcher.active_url.trim();
    let default_trimmed = switcher.default_url.map(str::trim);

    // 1. Canonical default route row.
    if let Some(default_url) = default_trimmed {
        let selected = !switcher.is_preview || active_trimmed == default_url;
        let on_select = switcher.on_select_route.clone();
        let subtitle = compact_route_host(default_url);
        list = list.child(route_menu_row(
            "right-panel-route-default",
            "panel.route-menu.default",
            "default",
            &subtitle,
            selected,
            fg,
            muted,
            accent,
            menu_highlight,
            Rc::new(move |window, cx| on_select(None, window, cx)),
        ));
    }

    // 2. Orbit instances for the backing project (skipping duplicates of `default_url`).
    let mut matched_active_in_list = default_trimmed == Some(active_trimmed);
    for inst in switcher.instances {
        let inst_url = inst.url.trim();
        if default_trimmed == Some(inst_url) {
            continue;
        }
        let selected = active_trimmed == inst_url;
        if selected {
            matched_active_in_list = true;
        }
        let target = inst_url.to_owned();
        let on_select = switcher.on_select_route.clone();
        let subtitle = inst
            .domain
            .clone()
            .unwrap_or_else(|| compact_route_host(inst_url));
        list = list.child(route_menu_row(
            SharedString::from(format!("right-panel-route-inst-{}", inst.id)),
            format!("panel.route-menu.instance.{}", inst.name),
            &inst.name,
            &subtitle,
            selected,
            fg,
            muted,
            accent,
            menu_highlight,
            Rc::new(move |window, cx| on_select(Some(target.clone()), window, cx)),
        ));
    }

    // 3. Active custom preview URL when not listed among Orbit instances.
    if switcher.is_preview && !matched_active_in_list {
        let host = compact_route_host(active_trimmed);
        let target = active_trimmed.to_owned();
        let on_select = switcher.on_select_route.clone();
        list = list.child(route_menu_row(
            "right-panel-route-custom-active",
            "panel.route-menu.preview",
            "preview",
            &host,
            true,
            fg,
            muted,
            warning,
            menu_highlight,
            Rc::new(move |window, cx| on_select(Some(target.clone()), window, cx)),
        ));
    }

    list = list.child(div().my(px(4.0)).h(px(1.0)).w_full().bg(divider_color));

    if switcher.is_preview {
        let on_reset = switcher.on_select_route.clone();
        list = list.child(
            h_flex()
                .id("right-panel-route-reset")
                .test_support()
                .a11y(
                    gpui_kit::Role::MenuItem,
                    "panel.route-menu.reset",
                    "Reset to default route",
                )
                .w_full()
                .min_h(px(MENU_ROW_HEIGHT_PX))
                .px(px(8.0))
                .py(px(4.0))
                .gap(px(8.0))
                .items_center()
                .rounded(px(MENU_ROW_RADIUS_PX))
                .cursor_pointer()
                .text_size(px(13.0))
                .text_color(fg)
                .hover(move |s| menu_highlight.hover_style(s))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    on_reset(None, window, cx);
                })
                .child("Reset to default"),
        );
    }

    let on_reload = switcher.on_reload.clone();
    list = list.child(
        h_flex()
            .id("right-panel-route-reload")
            .test_support()
            .a11y(
                gpui_kit::Role::MenuItem,
                "panel.route-menu.reload",
                "Reload panel",
            )
            .w_full()
            .min_h(px(MENU_ROW_HEIGHT_PX))
            .px(px(8.0))
            .py(px(4.0))
            .gap(px(8.0))
            .items_center()
            .rounded(px(MENU_ROW_RADIUS_PX))
            .cursor_pointer()
            .text_size(px(13.0))
            .text_color(fg)
            .hover(move |s| menu_highlight.hover_style(s))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                on_reload(window, cx);
            })
            .child("Reload panel"),
    );

    anchor = anchor.child(
        div()
            .absolute()
            .top(px(ADD_BUTTON_SIZE_PX + MENU_SIDE_OFFSET_PX))
            .right_0()
            .child(
                conn_ui::overlay::deferred(
                    gpui_kit::anchored()
                        .snap_to_window_with_margin(px(8.0))
                        .child(list),
                )
                .with_priority(conn_ui::chrome::PANEL_MENU_LAYER_PRIORITY),
            ),
    );
    anchor
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders one route switcher menu row with active state and subtitle"
)]
fn route_menu_row(
    id: impl Into<SharedString>,
    ax_id: impl Into<SharedString>,
    title: &str,
    subtitle: &str,
    selected: bool,
    fg: Hsla,
    muted: Hsla,
    dot_color: Hsla,
    highlight: crate::sidebar::thread_menu::MenuHighlight,
    on_press: Rc<dyn Fn(&mut Window, &mut App)>,
) -> impl IntoElement {
    let group: SharedString = id.into();
    let title_owned = title.to_owned();
    let subtitle_owned = subtitle.to_owned();
    h_flex()
        .id(group.clone())
        .test_support()
        .group(group.clone())
        .a11y(gpui_kit::Role::MenuItem, ax_id.into(), title_owned.clone())
        .w_full()
        .min_h(px(MENU_ROW_HEIGHT_PX))
        .px(px(8.0))
        .py(px(4.0))
        .gap(px(8.0))
        .items_center()
        .rounded(px(MENU_ROW_RADIUS_PX))
        .cursor_pointer()
        .hover(move |s| highlight.hover_style(s))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_press(window, cx);
        })
        .child(
            div()
                .size(px(6.0))
                .flex_shrink_0()
                .rounded(px(99.0))
                .when(selected, |el| el.bg(dot_color)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(13.0))
                        .line_height(px(16.0))
                        .text_color(fg)
                        .truncate()
                        .child(title_owned),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .line_height(px(14.0))
                        .text_color(muted)
                        .group_hover(group, move |s| s.text_color(highlight.fg))
                        .truncate()
                        .child(subtitle_owned),
                ),
        )
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders one right-panel header icon toggle button with accessibility metadata"
)]
fn header_icon_toggle(
    id: &'static str,
    ax_id: &'static str,
    ax_label: &'static str,
    icon_path: &'static str,
    side: f32,
    pressed: bool,
    fg: Hsla,
    muted: Hsla,
    highlight: Hsla,
    on_press: Rc<dyn Fn(&mut Window, &mut App)>,
) -> impl IntoElement {
    let icon_color = if pressed { fg } else { muted };
    div()
        .id(id)
        .test_support()
        .a11y_button(ax_id, ax_label)
        .aria_selected(pressed)
        .size(px(side))
        .rounded(px(TAB_RADIUS_PX))
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .when(pressed, |el| el.bg(highlight))
        .hover(move |s| s.bg(highlight))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_press(window, cx);
        })
        .child(superhero_icon(icon_path, HEADER_ICON_PX, icon_color))
}

pub(crate) use conn_ui::chrome::dropdown_glass_shadow;

/// The menu of the "+".
pub(crate) struct AddMenu<'a> {
    pub(crate) tokens: &'a Tokens,
    pub(crate) items: Vec<PanelMenuItem>,
    /// The panels registered now, which decide what opens in a window.
    pub(crate) addons: &'a [PanelAddon],
    /// The window's height: a menu that does not fit in it scrolls.
    pub(crate) window_height: Option<Pixels>,
    /// Told where the menu is, for a root that closes it for a press beside it.
    pub(crate) place: Option<MenuPlace>,
    /// How far under the top of the "+" the menu starts.
    pub(crate) top: f32,
    pub(crate) on_add_tab: Rc<dyn Fn(RightPanelTab, &mut Window, &mut App)>,
    pub(crate) on_dismiss: Rc<dyn Fn(&mut Window, &mut App)>,
    /// The rows also open their panel in a window, from buttons at their end.
    pub(crate) windows: Option<AddMenuWindows>,
}

#[cfg(test)]
pub(crate) fn render_add_panel_menu(
    tokens: &Tokens,
    available_tabs: &[RightPanelTab],
    addons: &[PanelAddon],
    has_project: bool,
    on_add_tab: Rc<dyn Fn(RightPanelTab, &mut Window, &mut App)>,
    on_dismiss: Rc<dyn Fn(&mut Window, &mut App)>,
) -> impl IntoElement {
    render_add_menu(AddMenu {
        tokens,
        items: panel_menu_items(available_tabs, addons, has_project),
        addons,
        window_height: None,
        place: None,
        top: ADD_BUTTON_SIZE_PX + MENU_SIDE_OFFSET_PX,
        on_add_tab,
        on_dismiss,
        windows: None,
    })
}

/// A button at the end of an add menu's row: it opens the row's panel in a window.
fn add_menu_window_button(
    row: (&str, &str),
    (id, words, icon): (&'static str, String, &'static str),
    color: Hsla,
    tokens: &Tokens,
    on_press: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (slug, label) = row;
    let fg = to_hsla(tokens.foreground);
    let hover = conn_ui::chrome::hover_fill(tokens);
    let group = SharedString::from(format!("right-panel-add-{slug}-{id}"));
    h_flex()
        .id(group.clone())
        .test_support()
        .group(group.clone())
        .a11y_button(
            format!("panel.add-menu.{slug}.{id}"),
            format!("{label}: {words}"),
        )
        .w(px(MENU_WINDOW_BUTTON_WIDTH_PX))
        .h(px(MENU_ROW_HEIGHT_PX))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(MENU_ROW_RADIUS_PX))
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_press(window, cx);
        })
        .conn_tooltip(words, tokens)
        .child(
            superhero_icon(icon, MENU_WINDOW_ICON_PX, color)
                .group_hover(group, move |s| s.text_color(fg)),
        )
}

pub(crate) fn render_add_menu(menu: AddMenu<'_>) -> impl IntoElement + use<> {
    let AddMenu {
        tokens,
        items,
        addons,
        window_height,
        place,
        top,
        on_add_tab,
        on_dismiss,
        windows,
    } = menu;
    // GPUI cannot blur what lies behind a popup, so use `dropdown-glass`'s own fallback for
    // that case (`@supports not (backdrop-filter)`: `var(--popover)`), not the 94% overlay.
    let overlay_bg = to_hsla(tokens.popover);
    let glass_border = to_hsla(tokens.foreground.with_alpha(0.08));
    let highlight = crate::sidebar::thread_menu::MenuHighlight::new(tokens);
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let icon_color = muted.opacity(MENU_ICON_OPACITY);
    let shadow = dropdown_glass_shadow(tokens);

    let mut list = div()
        .id("right-panel-add-menu")
        .test_support()
        .a11y(gpui_kit::Role::Menu, "panel.add-menu", "Add panel")
        .flex()
        .flex_col()
        .min_w(px(MENU_MIN_WIDTH_PX))
        .p(px(4.0))
        .rounded(px(MENU_RADIUS_PX))
        .bg(overlay_bg)
        .border_1()
        .border_color(glass_border)
        .shadow(vec![shadow])
        .floating_surface()
        .dismissed_by_press_on_sheet(move |window, cx| on_dismiss(window, cx))
        .when_some(window_height, |list, height| {
            list.max_h(height - px(2.0 * MENU_WINDOW_MARGIN_PX))
                .overflow_y_scroll()
        });

    for item in items {
        let slug = item.slug();
        let group = SharedString::from(item.add_menu_element_id());
        let windows = windows
            .as_ref()
            .filter(|_| item.available && super::window::offered_in_window(&item.tab, addons))
            .map(|windows| (windows.clone(), item.tab.clone(), item.label.clone()));
        let on_click = add_menu_row_on_click(&item, on_add_tab.clone());
        let PanelMenuItem {
            tab: _,
            label,
            icon,
            shortcut,
            available: _,
        } = item;
        let mut row = h_flex()
            .id(group.clone())
            .test_support()
            .group(group.clone())
            .a11y(
                gpui_kit::Role::MenuItem,
                format!("panel.add-menu.{slug}"),
                label.clone(),
            )
            .w_full()
            .min_h(px(MENU_ROW_HEIGHT_PX))
            .flex_shrink_0()
            .px(px(8.0))
            .py(px(4.0))
            .gap(px(8.0))
            .items_center()
            .rounded(px(MENU_ROW_RADIUS_PX))
            .text_size(px(TAB_FONT_SIZE_PX))
            .line_height(px(TAB_LINE_HEIGHT_PX))
            .text_color(fg)
            .child(
                superhero_icon(icon, HEADER_ICON_PX, icon_color)
                    .group_hover(group.clone(), move |s| s.text_color(highlight.fg)),
            )
            .child(div().min_w_0().truncate().child(label))
            .child(
                div()
                    .ml_auto()
                    .flex_shrink_0()
                    .text_size(px(MENU_SHORTCUT_FONT_PX))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(muted)
                    .group_hover(group.clone(), move |s| s.text_color(highlight.fg))
                    .child(shortcut),
            );
        // Browser profiles submenu is out of scope (`docs/scope.md` #17/#31): no chevron.
        row = if let Some(on_click) = on_click {
            row.cursor_pointer()
                .hover(move |s| highlight.hover_style(s))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    on_click(window, cx);
                })
        } else {
            row.opacity(MENU_DISABLED_OPACITY)
        };
        let Some((windows, tab, label)) = windows else {
            list = list.child(row);
            continue;
        };
        // Beside the row, not in it: each is a control of its own.
        let row = row.w_auto().min_w_0().flex_1();
        let last = windows.last.map(|(group, name)| {
            let (tab, on_open) = (tab.clone(), windows.on_open.clone());
            let words = open_in_window_label(&name);
            add_menu_window_button(
                (&slug, &label),
                ("last-window", words, WINDOW_ICON),
                muted,
                tokens,
                move |window, cx| {
                    on_open(tab.clone(), WindowTarget::Group(group.clone()), window, cx);
                },
            )
        });
        let on_open = windows.on_open;
        let new = add_menu_window_button(
            (&slug, &label),
            ("new-window", OPEN_IN_NEW_WINDOW.to_owned(), NEW_WINDOW_ICON),
            muted,
            tokens,
            move |window, cx| on_open(tab.clone(), WindowTarget::New, window, cx),
        );
        list = list.child(
            h_flex()
                .id(SharedString::from(format!("right-panel-add-row-{slug}")))
                .a11y_group(format!("panel.add-menu.{slug}.row"), label.clone())
                .w_full()
                .flex_shrink_0()
                .child(row)
                .children(last)
                .child(new),
        );
    }

    div().absolute().top(px(top)).left_0().child(
        conn_ui::overlay::deferred(
            gpui_kit::anchored()
                .snap_to_window_with_margin(px(MENU_WINDOW_MARGIN_PX))
                .child(match place {
                    Some(place) => place.menu(list).into_any_element(),
                    None => list.into_any_element(),
                }),
        )
        .with_priority(conn_ui::chrome::PANEL_MENU_LAYER_PRIORITY),
    )
}

/// The empty right panel: Conn's `RightPanelEmptyState` (`Open a surface`), the `+` menu's rows
/// listed in the panel body. Picking one opens that surface as a tab.
pub(crate) fn render_panel_launcher(
    tokens: &Tokens,
    available_tabs: &[RightPanelTab],
    addons: &[PanelAddon],
    has_project: bool,
    on_add_tab: Rc<dyn Fn(RightPanelTab, &mut Window, &mut App)>,
) -> impl IntoElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    // `hover:bg-accent/60`.
    let hover_bg = to_hsla(tokens.shell_highlight);

    let mut rows = div().flex().flex_col().gap(px(2.0));
    for item in panel_menu_items(available_tabs, addons, has_project) {
        let slug = item.slug();
        let on_click = launcher_row_on_click(&item, on_add_tab.clone());
        let label = item.label;
        let mut row = h_flex()
            .id(SharedString::from(format!("right-panel-launcher-{slug}")))
            .test_support()
            .a11y_button(format!("panel.launcher.{slug}"), label.clone())
            .w_full()
            .h(px(LAUNCHER_ROW_HEIGHT_PX))
            .px(px(10.0))
            .gap(px(10.0))
            .items_center()
            .rounded(px(CONTROL_RADIUS_PX))
            .text_size(px(TAB_FONT_SIZE_PX))
            .line_height(px(TAB_LINE_HEIGHT_PX))
            .text_color(fg)
            .child(superhero_icon(item.icon, HEADER_ICON_PX, fg))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(MENU_SHORTCUT_FONT_PX))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(item.shortcut),
            );
        row = if let Some(on_click) = on_click {
            row.cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    on_click(window, cx);
                })
        } else {
            // `opacity-50`.
            row.opacity(0.5)
        };
        rows = rows.child(row);
    }

    div()
        .id("right-panel-launcher")
        .a11y_group("panel.launcher", "Open a surface")
        .flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .px(px(24.0))
        .child(
            div()
                .w_full()
                .max_w(px(LAUNCHER_MAX_WIDTH_PX))
                .py(px(24.0))
                .child(
                    div()
                        .mb(px(12.0))
                        .text_center()
                        .text_size(px(TAB_FONT_SIZE_PX))
                        .line_height(px(TAB_LINE_HEIGHT_PX))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(fg)
                        .child("Open a surface"),
                )
                .child(rows),
        )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::panels::addons::PanelAddonManifest;
    use gpui_kit::AssetSource as _;

    fn sample_addon(id: &str, name: &str, icon: Option<&str>, needs_project: bool) -> PanelAddon {
        PanelAddon {
            manifest: PanelAddonManifest {
                id: id.to_owned(),
                name: name.to_owned(),
                icon: icon.map(str::to_owned),
                needs_project,
                entry: Some("dist/index.html".to_owned()),
                url: None,
                preview_url: None,
                orbit_project: None,
                dev_url: None,
                profile_origins: None,
                orbit_route: None,
                settings: None,
                order: None,
                capabilities: Vec::new(),
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: Some(PathBuf::from("/tmp/panel-addon")),
            entry_rel_path: Some("dist/index.html".to_owned()),
            synced: false,
            bundled: false,
            placeholder: None,
        }
    }

    /// Whatever the header's width, its parts and the open tab add up to it at most.
    #[test]
    fn the_header_leaves_the_open_tab_its_width() {
        // The narrowest panel: the smallest window with the thread list open.
        for width in 264..=900 {
            for tab in [60.0, 108.0, TAB_MAX_WIDTH_PX] {
                for route in [false, true] {
                    let width = width as f32;
                    let fit = HeaderFit::for_width(width, tab, route, false);
                    let switcher = match (route, fit.route) {
                        (false, _) => 0.0,
                        (true, RouteFit::Icon) => ADD_BUTTON_SIZE_PX + fit.gap,
                        (true, RouteFit::Label(most)) => most + fit.gap,
                    };
                    let needed = fit.pad_start
                        + tab
                        + ADD_BUTTON_SIZE_PX
                        + switcher
                        + 2.0 * fit.button
                        + 3.0 * fit.gap
                        + fit.pad_end;
                    assert!(
                        needed <= width,
                        "{width}, {tab}, {route}: {needed}, {fit:?}"
                    );
                }
            }
        }
        assert_eq!(
            HeaderFit::for_width(480.0, TAB_MAX_WIDTH_PX, true, false),
            HeaderFit::ROOMY
        );
        assert_eq!(
            HeaderFit::for_width(360.0, TAB_MAX_WIDTH_PX, false, false),
            HeaderFit::ROOMY
        );
    }

    #[test]
    fn add_menu_matches_conn_order_and_shortcuts() {
        let rows: Vec<(&str, &str)> = RightPanelTab::MENU_ORDER
            .iter()
            .map(|t| (panel_tab_label(t, &[]), t.menu_shortcut()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("Browser", "B"),
                ("Database", "Q"),
                ("Terminal", "T"),
                ("Files", "F"),
                ("Diff", "D"),
                ("Device", "M"),
            ]
        );
        assert_eq!(
            RightPanelTab::from_menu_shortcut("q"),
            Some(RightPanelTab::Database)
        );
        assert_eq!(RightPanelTab::from_menu_shortcut("p"), None);
        // The catalog add-ons keep their letters; they are not built-ins.
        for (id, key) in [
            ("api-addon", "R"),
            ("mcp-addon", "I"),
            ("linked-items-addon", "L"),
            ("orbit", "K"),
        ] {
            assert_eq!(RightPanelTab::Addon(id.to_owned()).menu_shortcut(), key);
            assert_eq!(RightPanelTab::from_menu_shortcut(key), None);
        }
    }

    #[test]
    fn catalog_shortcuts_resolve_only_to_installed_offered_addons() {
        let resolve = crate::app::resolve_menu_shortcut_tab;
        // Not installed: `R`, `I`, `L` and `K` open nothing, and no menu row appears.
        for key in ["r", "R", "i", "I", "l", "L", "k", "K"] {
            assert_eq!(resolve(key, &[]), None, "{key} with no add-on installed");
        }
        let empty = panel_menu_items(&RightPanelTab::MENU_ORDER, &[], true);
        assert!(empty.iter().all(|row| row.tab.addon_id().is_none()));
        // Built-ins still resolve. Pull requests have no row or letter of their own.
        assert_eq!(resolve("m", &[]), Some(RightPanelTab::Device));
        assert_eq!(resolve("p", &[]), None);

        let installed = vec![
            sample_addon("api-addon", "API", Some("webhook"), false),
            sample_addon("mcp-addon", "MCP Client", Some("mcp"), false),
            sample_addon("linked-items-addon", "Linked items", Some("link"), false),
            sample_addon("orbit", "Mission Control", Some("orbit"), false),
        ];
        for (key, id) in [
            ("r", "api-addon"),
            ("I", "mcp-addon"),
            ("l", "linked-items-addon"),
            ("k", "orbit"),
        ] {
            assert_eq!(
                resolve(key, &installed),
                Some(RightPanelTab::Addon(id.to_owned()))
            );
        }
        // Each installed add-on is one catalog row with its letter.
        let mut available: Vec<RightPanelTab> = RightPanelTab::MENU_ORDER.into_iter().collect();
        available.push(RightPanelTab::Addon("api-addon".to_owned()));
        let rows = panel_menu_items(&available, &installed, true);
        let catalog: Vec<_> = rows
            .iter()
            .filter(|row| row.tab.addon_id().is_some())
            .map(|row| {
                (
                    row.tab.addon_id().unwrap_or_default(),
                    row.shortcut,
                    row.available,
                )
            })
            .collect();
        assert_eq!(
            catalog,
            [
                ("api-addon", "R", true),
                ("mcp-addon", "I", false),
                ("linked-items-addon", "L", false),
                ("orbit", "K", false),
            ]
        );
        assert_eq!(rows.len(), RightPanelTab::MENU_ORDER.len() + 4);

        // An add-on the profile hides: no row and no shortcut.
        let mut hidden = installed;
        hidden[0].placeholder = Some(crate::panels::addons::PanelPlaceholder::Hidden);
        assert_eq!(resolve("r", &hidden), None);
        assert!(
            !panel_menu_items(&available, &hidden, true)
                .iter()
                .any(|row| row.tab == RightPanelTab::Addon("api-addon".to_owned()))
        );
    }

    #[test]
    fn menu_and_launcher_share_one_item_list() {
        let items = panel_menu_items(&[RightPanelTab::Browser, RightPanelTab::Diff], &[], true);
        let order: Vec<RightPanelTab> = items.iter().map(|item| item.tab.clone()).collect();
        let expected: Vec<RightPanelTab> = RightPanelTab::MENU_ORDER
            .into_iter()
            .filter(crate::panels::is_tab_enabled)
            .collect();
        assert_eq!(order, expected);
        let available: Vec<&str> = items
            .iter()
            .filter(|item| item.available)
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(available, ["Browser", "Diff"]);
        assert_eq!(
            items[0].icon,
            panel_tab_icon_path(&RightPanelTab::Browser, &[])
        );
    }

    /// Files browses the folder the agent runs in, and a No project thread has one too, so the
    /// `+` menu and the launcher list every built-in surface there (Nick, 2026-12-03). Before,
    /// Files was left out and Nick could not read a No project thread's `AGENTS.md`.
    #[test]
    fn menu_lists_every_built_in_surface_without_a_project() {
        let all = RightPanelTab::MENU_ORDER;
        let rows = |has_project| -> Vec<(String, bool)> {
            panel_menu_items(&all, &[], has_project)
                .into_iter()
                .map(|item| (item.label, item.available))
                .collect()
        };
        let without = rows(false);
        assert_eq!(without, rows(true));
        let files = without
            .iter()
            .position(|(label, _)| label == "Files")
            .expect("Files is listed without a project");
        assert!(without[files].1, "and it is enabled");
        assert_eq!(without[files - 1].0, "Terminal", "in its usual place");
        let items = panel_menu_items(&all, &[], false);
        let item = &items[files];
        assert_eq!(item.tab, RightPanelTab::Files);
        assert_eq!(item.shortcut, "F");
        assert_eq!(item.slug(), "files");
        assert_eq!(item.add_menu_element_id(), "right-panel-add-Files");
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn the_bundled_api_panel_keeps_one_api_client_row_in_and_out_of_a_project() {
        let addons = vec![sample_addon("api-addon", "API", Some("plug"), false)];
        let mut available: Vec<RightPanelTab> = RightPanelTab::MENU_ORDER.into_iter().collect();
        available.push(RightPanelTab::Addon("api-addon".into()));
        for has_project in [true, false] {
            let items = panel_menu_items(&available, &addons, has_project);
            let api_rows: Vec<_> = items
                .iter()
                .filter(|item| item.label.starts_with("API"))
                .collect();
            assert_eq!(api_rows.len(), 1, "has_project={has_project}");
            assert!(api_rows[0].available, "has_project={has_project}");
            assert_eq!(api_rows[0].tab, RightPanelTab::Addon("api-addon".into()));
            assert_eq!(api_rows[0].label, "API");
            assert_eq!(
                api_rows[0].add_menu_element_id(),
                "right-panel-add-addon.api-addon"
            );
            assert_eq!(panel_tab_label(&api_rows[0].tab, &addons), "API");
            assert_eq!(api_rows[0].shortcut, "R");
        }
    }

    #[test]
    fn shipped_api_manifest_picker_selection_r_dispatch_and_duplicate_labels_use_canonical_ids() {
        let manifest: super::super::addons::PanelAddonManifest =
            serde_json::from_str(include_str!("../../../../panels/api/conn-panel.json"))
                .expect("shipped api conn-panel.json should parse");
        assert_eq!(manifest.id, "api-addon");
        assert_eq!(manifest.name, "API");
        assert!(
            manifest
                .tools
                .iter()
                .any(|t| t.name == "api_request" && t.description.contains("API panel")),
            "shipped manifest must preserve api_request with API panel description"
        );

        let shipped_api = PanelAddon {
            manifest,
            root_dir: None,
            entry_rel_path: Some("dist/index.html".to_owned()),
            synced: false,
            bundled: true,
            placeholder: None,
        };
        let duplicate_local = sample_addon("api", "API", Some("plug"), false);
        let duplicate_orbit = sample_addon("company-api", "API", Some("plug"), true);
        let addons = vec![shipped_api, duplicate_local, duplicate_orbit];

        let mut available: Vec<RightPanelTab> = RightPanelTab::MENU_ORDER.into_iter().collect();
        available.push(RightPanelTab::Addon("api-addon".to_owned()));
        available.push(RightPanelTab::Addon("api".to_owned()));
        available.push(RightPanelTab::Addon("company-api".to_owned()));

        // R shortcut dispatch selects canonical api-addon and labels its tab API.
        let r_tab = crate::app::resolve_menu_shortcut_tab("r", &addons);
        assert_eq!(r_tab, Some(RightPanelTab::Addon("api-addon".to_owned())));
        assert_eq!(
            panel_tab_label(r_tab.as_ref().expect("r tab"), &addons),
            "API"
        );

        for has_project in [true, false] {
            let items = panel_menu_items(&available, &addons, has_project);
            let api_rows: Vec<_> = items.iter().filter(|item| item.label == "API").collect();
            let expected_ids: Vec<&str> = if has_project {
                vec![
                    "right-panel-add-addon.api-addon",
                    "right-panel-add-addon.api",
                    "right-panel-add-addon.company-api",
                ]
            } else {
                vec![
                    "right-panel-add-addon.api-addon",
                    "right-panel-add-addon.api",
                ]
            };
            let actual_ids: Vec<String> = api_rows
                .iter()
                .map(|row| row.add_menu_element_id())
                .collect();
            assert_eq!(actual_ids, expected_ids, "has_project={has_project}");

            for (row, expected_tab_id) in api_rows.iter().zip(if has_project {
                vec!["api-addon", "api", "company-api"]
            } else {
                vec!["api-addon", "api"]
            }) {
                assert!(row.available, "row {expected_tab_id} must be enabled");
                assert_eq!(row.tab, RightPanelTab::Addon(expected_tab_id.to_owned()));
                assert_eq!(panel_tab_label(&row.tab, &addons), "API");

                // Exercise the real `+` menu click callback.
                let opened_add = std::rc::Rc::new(std::cell::RefCell::new(None));
                let opened_add_capture = std::rc::Rc::clone(&opened_add);
                let on_add_menu: Rc<dyn Fn(RightPanelTab, &mut (), &mut ())> =
                    Rc::new(move |tab, _, _| {
                        *opened_add_capture.borrow_mut() = Some(tab);
                    });
                let click_add = add_menu_row_on_click(row, on_add_menu)
                    .expect("enabled + menu row must register a click handler");
                click_add(&mut (), &mut ());
                let opened_add_tab = opened_add
                    .borrow()
                    .clone()
                    .expect("+ menu click must open a tab");
                assert_eq!(
                    opened_add_tab,
                    RightPanelTab::Addon(expected_tab_id.to_owned())
                );
                assert_eq!(panel_tab_label(&opened_add_tab, &addons), "API");

                // Exercise the real launcher click callback.
                let opened_launcher = std::rc::Rc::new(std::cell::RefCell::new(None));
                let opened_launcher_capture = std::rc::Rc::clone(&opened_launcher);
                let on_launcher: Rc<dyn Fn(RightPanelTab, &mut (), &mut ())> =
                    Rc::new(move |tab, _, _| {
                        *opened_launcher_capture.borrow_mut() = Some(tab);
                    });
                let click_launcher = launcher_row_on_click(row, on_launcher)
                    .expect("enabled launcher row must register a click handler");
                click_launcher(&mut (), &mut ());
                let opened_launcher_tab = opened_launcher
                    .borrow()
                    .clone()
                    .expect("launcher click must open a tab");
                assert_eq!(
                    opened_launcher_tab,
                    RightPanelTab::Addon(expected_tab_id.to_owned())
                );
                assert_eq!(panel_tab_label(&opened_launcher_tab, &addons), "API");
            }
        }

        // Disabled row registers neither click callback.
        let disabled_items = panel_menu_items(&RightPanelTab::MENU_ORDER, &addons, true);
        let disabled_api = disabled_items
            .iter()
            .find(|item| item.tab == RightPanelTab::Addon("api-addon".to_owned()))
            .expect("api-addon row present when disabled");
        assert!(!disabled_api.available);
        let noop: Rc<dyn Fn(RightPanelTab, &mut (), &mut ())> = Rc::new(|_, _, _| {});
        assert!(add_menu_row_on_click(disabled_api, noop.clone()).is_none());
        assert!(launcher_row_on_click(disabled_api, noop).is_none());
    }

    #[cfg(feature = "panel-api")]
    #[test]
    fn the_api_shortcut_follows_the_profile_order_and_project_requirement() {
        let mut radar = sample_addon("radar", "Radar", None, false);
        radar.manifest.order = Some(1);
        let mut api = sample_addon("api-addon", "API", None, true);
        api.manifest.order = Some(2);
        let addons = [radar, api];
        for has_project in [true, false] {
            let menu = panel_menu_items(&[], &addons, has_project);
            let rows: Vec<_> = menu
                .iter()
                .filter(|row| matches!(row.tab, RightPanelTab::Addon(_)))
                .map(|row| (row.label.as_str(), row.shortcut))
                .collect();
            if has_project {
                assert_eq!(rows, [("Radar", ""), ("API", "R")]);
            } else {
                assert_eq!(rows, [("Radar", "")]);
            }
        }
    }

    #[test]
    fn menu_includes_addons_and_filters_needs_project_addons() {
        let addons = vec![
            sample_addon("api-addon", "API", Some("plug"), false),
            sample_addon("repo-tools", "Repo Tools", Some("code"), true),
        ];
        let mut available: Vec<RightPanelTab> = RightPanelTab::MENU_ORDER.into_iter().collect();
        available.push(RightPanelTab::Addon("api-addon".to_owned()));
        available.push(RightPanelTab::Addon("repo-tools".to_owned()));

        let with_project = panel_menu_items(&available, &addons, true);
        let api_row = with_project
            .iter()
            .find(|item| item.tab == RightPanelTab::Addon("api-addon".to_owned()))
            .expect("api-addon should appear when project is open");
        assert_eq!(api_row.label, "API");
        assert_eq!(api_row.icon, "superhero/plug.svg");
        assert_eq!(api_row.slug(), "addon.api-addon");
        assert!(api_row.available);
        #[cfg(feature = "panel-api")]
        {
            // The API add-on is one catalog row with the `R` shortcut.
            assert_eq!(api_row.shortcut, "R");
            let api_rows = with_project.iter().filter(|i| i.label.starts_with("API"));
            assert_eq!(api_rows.count(), 1);
        }

        let repo_row = with_project
            .iter()
            .find(|item| item.tab == RightPanelTab::Addon("repo-tools".to_owned()))
            .expect("repo-tools should appear when project is open");
        assert_eq!(repo_row.label, "Repo Tools");
        assert_eq!(repo_row.icon, "superhero/code.svg");

        let without_project = panel_menu_items(&available, &addons, false);
        assert!(
            without_project
                .iter()
                .any(|item| item.tab == RightPanelTab::Addon("api-addon".to_owned())),
            "needsProject=false add-on stays offered without a project"
        );
        assert!(
            !without_project
                .iter()
                .any(|item| item.tab == RightPanelTab::Addon("repo-tools".to_owned())),
            "needsProject=true add-on is hidden without a project"
        );
    }

    #[test]
    fn shipped_mcp_manifest_slot_shortcut_and_explicit_order() {
        let manifest: super::super::addons::PanelAddonManifest =
            serde_json::from_str(include_str!("../../../../panels/mcp/conn-panel.json"))
                .expect("shipped mcp conn-panel.json should parse");
        assert_eq!(manifest.id, "mcp-addon");
        assert_eq!(manifest.name, "MCP Client");
        assert_eq!(manifest.icon.as_deref(), Some("mcp"));
        assert!(!manifest.needs_project);

        let shipped_mcp = PanelAddon {
            manifest,
            root_dir: None,
            entry_rel_path: Some("dist/index.html".to_owned()),
            synced: false,
            bundled: true,
            placeholder: None,
        };
        assert_eq!(shipped_mcp.icon_path(), "brand/mcp.svg");

        let addons = vec![shipped_mcp.clone()];
        let mut available: Vec<RightPanelTab> = RightPanelTab::MENU_ORDER.into_iter().collect();
        available.push(RightPanelTab::Addon("mcp-addon".to_owned()));

        // `I` shortcut routes directly to `mcp-addon`.
        let i_tab = crate::app::resolve_menu_shortcut_tab("i", &addons);
        assert_eq!(i_tab, Some(RightPanelTab::Addon("mcp-addon".to_owned())));
        assert_eq!(
            panel_tab_label(i_tab.as_ref().expect("i tab"), &addons),
            "MCP Client"
        );

        // `mcp-addon` is a single catalog row with `I`.
        for has_project in [true, false] {
            let items = panel_menu_items(&available, &addons, has_project);
            let mcp_rows: Vec<_> = items
                .iter()
                .filter(|item| item.tab == RightPanelTab::Addon("mcp-addon".to_owned()))
                .collect();
            assert_eq!(mcp_rows.len(), 1, "has_project={has_project}");
            assert_eq!(mcp_rows[0].shortcut, "I");
            assert_eq!(mcp_rows[0].icon, "brand/mcp.svg");
        }

        // With explicit profile ordering, `mcp-addon` moves into the ordered add-on section while
        // keeping its `I` shortcut.
        let mut ordered_mcp = shipped_mcp;
        ordered_mcp.manifest.order = Some(2);
        let mut other = sample_addon("radar", "Radar", Some("globe"), false);
        other.manifest.order = Some(1);
        let ordered_addons = vec![other, ordered_mcp];
        let mut ordered_available = available;
        ordered_available.push(RightPanelTab::Addon("radar".to_owned()));
        let ordered_items = panel_menu_items(&ordered_available, &ordered_addons, true);
        let addon_rows: Vec<_> = ordered_items
            .iter()
            .filter(|row| matches!(row.tab, RightPanelTab::Addon(_)))
            .map(|row| (row.label.as_str(), row.shortcut))
            .collect();
        assert_eq!(addon_rows, [("Radar", ""), ("MCP Client", "I")]);
    }

    #[test]
    fn bundled_linked_items_addon_owns_menu_slot_and_l_shortcut() {
        let manifest: super::super::addons::PanelAddonManifest = serde_json::from_str(
            include_str!("../../../../panels/linked-items/conn-panel.json"),
        )
        .expect("shipped linked-items conn-panel.json should parse");
        assert_eq!(manifest.id, "linked-items-addon");
        assert_eq!(manifest.name, "Linked items");
        assert_eq!(manifest.icon.as_deref(), Some("link"));
        assert!(!manifest.needs_project);

        let shipped_linked = PanelAddon {
            manifest,
            root_dir: None,
            entry_rel_path: Some("dist/index.html".to_owned()),
            synced: false,
            bundled: true,
            placeholder: None,
        };
        assert_eq!(shipped_linked.icon_path(), "superhero/link.svg");

        let addons = vec![shipped_linked.clone()];
        let mut available: Vec<RightPanelTab> = RightPanelTab::MENU_ORDER.into_iter().collect();
        available.push(RightPanelTab::Addon("linked-items-addon".to_owned()));

        let l_tab = crate::app::resolve_menu_shortcut_tab("l", &addons);
        assert_eq!(
            l_tab,
            Some(RightPanelTab::Addon("linked-items-addon".to_owned()))
        );
        assert_eq!(
            panel_tab_label(l_tab.as_ref().expect("l tab"), &addons),
            "Linked items"
        );

        for has_project in [true, false] {
            let items = panel_menu_items(&available, &addons, has_project);
            let rows: Vec<_> = items
                .iter()
                .filter(|item| item.tab == RightPanelTab::Addon("linked-items-addon".to_owned()))
                .collect();
            assert_eq!(rows.len(), 1, "has_project={has_project}");
            assert_eq!(rows[0].shortcut, "L");
            assert_eq!(rows[0].icon, "superhero/link.svg");
        }

        // With explicit profile ordering, `linked-items-addon` moves into the ordered add-on
        // section while keeping its `L` shortcut.
        let mut ordered_linked = shipped_linked;
        ordered_linked.manifest.order = Some(2);
        let mut other = sample_addon("radar", "Radar", Some("globe"), false);
        other.manifest.order = Some(1);
        let ordered_addons = vec![other, ordered_linked];
        let mut ordered_available = available;
        ordered_available.push(RightPanelTab::Addon("radar".to_owned()));
        let ordered_items = panel_menu_items(&ordered_available, &ordered_addons, true);
        let addon_rows: Vec<_> = ordered_items
            .iter()
            .filter(|row| matches!(row.tab, RightPanelTab::Addon(_)))
            .map(|row| (row.label.as_str(), row.shortcut))
            .collect();
        assert_eq!(addon_rows, [("Radar", ""), ("Linked items", "L")]);
    }

    #[test]
    fn header_superhero_icons_exist_in_embedded_assets() {
        let assets = crate::superhero::AppAssets;
        let mut paths: Vec<&str> = RightPanelTab::MENU_ORDER
            .iter()
            .map(|t| panel_tab_icon_path(t, &[]))
            .collect();
        paths.extend([
            "superhero/chevron-right.svg",
            "superhero/add.svg",
            "superhero/close.svg",
            "superhero/maximize.svg",
            "superhero/minimize.svg",
            "superhero/panel-bottom.svg",
            "superhero/sidebar-right.svg",
        ]);
        for path in paths {
            let loaded = assets.load(path).expect("asset load should not fail");
            assert!(
                loaded.is_some(),
                "header superheroicon `{path}` must exist in embedded assets"
            );
        }
    }
}
