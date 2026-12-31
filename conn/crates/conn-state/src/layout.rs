/// Minimum sidebar width in CSS pixels: traffic lights `90` + Hide `28` + update `28` + gap `4` +
/// Settings `28` + right inset `10` = `188px` of full-size header controls, plus `20px` clearance
/// between Hide and the trailing group.
pub const SIDEBAR_MIN_WIDTH: f32 = 208.0;
/// Maximum sidebar width in CSS pixels.
pub const SIDEBAR_MAX_WIDTH: f32 = 480.0;
/// Default sidebar width in CSS pixels.
pub const SIDEBAR_DEFAULT_WIDTH: f32 = 233.0;

/// Minimum right-panel width in CSS pixels (Conn `PREVIEW_PANEL_MIN_WIDTH`).
pub const RIGHT_PANEL_MIN_WIDTH: f32 = 360.0;
/// The widest right-panel width kept or restored, a bound for stored values only. What a panel
/// may take is the window's (`right_panel_max_width`): Conn has no fixed cap, so a wide display
/// can give the panel most of its width.
pub const RIGHT_PANEL_MAX_WIDTH: f32 = 8192.0;
/// Default right-panel width in CSS pixels (Conn `PREVIEW_PANEL_DEFAULT_WIDTH`).
pub const RIGHT_PANEL_DEFAULT_WIDTH: f32 = 600.0;

/// Catalog id of the API client add-on (formerly the built-in `"api"` surface).
pub const API_ADDON_ID: &str = "api-addon";
/// Catalog id of the MCP client add-on (formerly the built-in `"mcp"` surface).
pub const MCP_ADDON_ID: &str = "mcp-addon";
/// Catalog id of the Linked items add-on (formerly the built-in `"linked-items"` surface).
pub const LINKED_ITEMS_ADDON_ID: &str = "linked-items-addon";
/// Catalog id of the Mission Control add-on (the Orbit panel registry's `"orbit"` panel). It
/// holds the Tasks board, task pages, insights and pull requests, and keeps their `K` shortcut.
pub const MISSION_CONTROL_ADDON_ID: &str = "orbit";
/// Id of the retired Pull requests add-on. Mission Control shows pull requests now: every saved
/// or shared tab of it reads as a Mission Control tab ([`RightPanelTab::from_serialized_str`],
/// [`crate::translate_retired_tabs`]).
pub const RETIRED_PULL_REQUEST_ADDON_ID: &str = "pull-request-addon";
/// Id of the retired Tasks add-on. Saved `"tasks"` and `"addon:tasks-addon"` tabs decode to it
/// so older layouts still load; the desktop drops such tabs when it restores them.
pub const RETIRED_TASKS_ADDON_ID: &str = "tasks-addon";

/// Top-level right-panel surfaces matching Conn desktop (`RightPanelTabs.tsx`, `rightPanelStore.ts`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RightPanelTab {
    Files,
    Diff,
    Terminal,
    Browser,
    Database,
    Device,
    /// A file opened from the Files tree (Conn's `file` surface); its path lives in
    /// [`PanelSurface::File`]. Not offered in the add menu.
    File,
    /// A dynamically discovered web-panel add-on (`~/.conn/panels/<id>/conn-panel.json`).
    Addon(String),
}

impl RightPanelTab {
    const ADDON_PREFIX: &str = "addon:";

    /// Returns the add-on id when this tab is [`RightPanelTab::Addon`].
    #[must_use]
    pub fn addon_id(&self) -> Option<&str> {
        match self {
            Self::Addon(id) => Some(id.as_str()),
            _ => None,
        }
    }

    /// Serialized wire/storage representation of this tab (`kebab-case` for built-ins,
    /// `"addon:<id>"` for add-ons).
    #[must_use]
    pub fn as_serialized_str(&self) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;
        match self {
            Self::Files => Cow::Borrowed("files"),
            Self::Diff => Cow::Borrowed("diff"),
            Self::Terminal => Cow::Borrowed("terminal"),
            Self::Browser => Cow::Borrowed("browser"),
            Self::Database => Cow::Borrowed("database"),
            Self::Device => Cow::Borrowed("device"),
            Self::File => Cow::Borrowed("file"),
            Self::Addon(id) => Cow::Owned(format!("{}{id}", Self::ADDON_PREFIX)),
        }
    }

    /// Whether `raw` is a name the retired pull request surfaces were saved under.
    pub(crate) fn names_retired_pull_requests(raw: &str) -> bool {
        matches!(raw, "pull-request" | "pull-requests")
            || raw.strip_prefix(Self::ADDON_PREFIX) == Some(RETIRED_PULL_REQUEST_ADDON_ID)
    }

    /// Parses the wire/storage representation produced by [`Self::as_serialized_str`].
    ///
    /// The retired built-in strings `"api"`, `"mcp"` and `"linked-items"` decode straight into
    /// their catalog add-ons, so a saved session restores one canonical identity. The retired
    /// `"tasks"` surface decodes as the retired Tasks add-on ([`RETIRED_TASKS_ADDON_ID`]), which
    /// clients drop on restore. The retired pull request surfaces (`"pull-request"`,
    /// `"pull-requests"` and their add-on) decode as Mission Control, which shows pull requests.
    #[must_use]
    pub fn from_serialized_str(raw: &str) -> Option<Self> {
        match raw {
            "files" => Some(Self::Files),
            "diff" => Some(Self::Diff),
            "terminal" => Some(Self::Terminal),
            "browser" => Some(Self::Browser),
            "api" => Some(Self::Addon(API_ADDON_ID.to_owned())),
            "database" => Some(Self::Database),
            "mcp" => Some(Self::Addon(MCP_ADDON_ID.to_owned())),
            "tasks" => Some(Self::Addon(RETIRED_TASKS_ADDON_ID.to_owned())),
            raw if Self::names_retired_pull_requests(raw) => {
                Some(Self::Addon(MISSION_CONTROL_ADDON_ID.to_owned()))
            }
            "linked-items" => Some(Self::Addon(LINKED_ITEMS_ADDON_ID.to_owned())),
            "device" => Some(Self::Device),
            "file" => Some(Self::File),
            other => other
                .strip_prefix(Self::ADDON_PREFIX)
                .filter(|id| !id.is_empty())
                .map(|id| Self::Addon(id.to_owned())),
        }
    }
}

impl serde::Serialize for RightPanelTab {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_serialized_str())
    }
}

impl<'de> serde::Deserialize<'de> for RightPanelTab {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_serialized_str(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown right panel tab: `{raw}`")))
    }
}

/// Names one browser tab; ids are never reused within a window.
pub type BrowserTabId = u64;

/// One open right-panel tab: a surface kind, a file with its project-relative path, or one of
/// any number of browser tabs (Conn's `browser:<tabId>`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PanelSurface {
    Kind(RightPanelTab),
    File(String),
    Browser(BrowserTabId),
    /// An Orbit Project document, read-only in the Files viewer. It needs no thread: the
    /// document comes from the Orbit Hub. It is not saved with the thread's tabs.
    OrbitDocument(crate::OrbitDocumentRef),
}

impl PanelSurface {
    /// The surface kind ([`RightPanelTab::File`] for a file).
    #[must_use]
    pub fn kind(&self) -> RightPanelTab {
        match self {
            Self::Kind(tab) => tab.clone(),
            Self::File(_) | Self::OrbitDocument(_) => RightPanelTab::File,
            Self::Browser(_) => RightPanelTab::Browser,
        }
    }

    /// The file path of a file surface.
    #[must_use]
    pub fn file_path(&self) -> Option<&str> {
        match self {
            Self::Kind(_) | Self::Browser(_) | Self::OrbitDocument(_) => None,
            Self::File(path) => Some(path),
        }
    }

    /// The Orbit document of an Orbit document surface.
    #[must_use]
    pub fn orbit_document(&self) -> Option<&crate::OrbitDocumentRef> {
        match self {
            Self::OrbitDocument(document) => Some(document),
            Self::Kind(_) | Self::File(_) | Self::Browser(_) => None,
        }
    }

    /// The tab title for a file: its base name (Conn's `surfaceTitle`).
    #[must_use]
    pub fn file_title(path: &str) -> &str {
        path.rsplit(['/', '\\']).next().unwrap_or(path)
    }
}

impl RightPanelTab {
    /// Surfaces in the order of Conn's add-surface (`+`) menu. Every built-in surface works in
    /// every thread, with or without a project: Files browses the folder the agent runs in, and
    /// a No project thread has one too (Nick, 2026-12-03). Only an add-on can ask for a project.
    ///
    /// Only real built-ins are listed. The API, MCP, Linked items and Mission Control surfaces
    /// are catalog add-ons; they keep their `R`, `I`, `L` and `K` shortcuts through
    /// [`Self::menu_shortcut`].
    pub const MENU_ORDER: [Self; 6] = [
        Self::Browser,
        Self::Database,
        Self::Terminal,
        Self::Files,
        Self::Diff,
        Self::Device,
    ];

    /// The surface's single-key shortcut in the add-surface menu.
    #[must_use]
    pub fn menu_shortcut(&self) -> &'static str {
        match self {
            Self::Browser => "B",
            Self::Database => "Q",
            Self::Terminal => "T",
            Self::Files => "F",
            Self::Diff => "D",
            Self::Device => "M",
            Self::Addon(id) => match id.as_str() {
                API_ADDON_ID => "R",
                MCP_ADDON_ID => "I",
                LINKED_ITEMS_ADDON_ID => "L",
                MISSION_CONTROL_ADDON_ID => "K",
                _ => "",
            },
            Self::File => "",
        }
    }

    /// The built-in surface whose menu shortcut is `key` (case-insensitive). Add-on shortcuts
    /// (`R`, `I`, `L`, `K`) resolve against the installed catalog, not here.
    #[must_use]
    pub fn from_menu_shortcut(key: &str) -> Option<Self> {
        Self::MENU_ORDER
            .into_iter()
            .find(|tab| tab.menu_shortcut().eq_ignore_ascii_case(key))
    }
}

/// Window layout state: sidebar, right panel, and selection.
#[derive(Clone, Debug, PartialEq)]
pub struct LayoutState {
    pub sidebar_open: bool,
    pub sidebar_width: f32,
    pub right_panel_open: bool,
    pub right_panel_width: f32,
    pub right_panel_tab: RightPanelTab,
    pub selected_project_id: Option<String>,
    pub selected_thread_id: Option<String>,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            sidebar_open: true,
            sidebar_width: SIDEBAR_DEFAULT_WIDTH,
            right_panel_open: false,
            right_panel_width: RIGHT_PANEL_DEFAULT_WIDTH,
            right_panel_tab: RightPanelTab::Files,
            selected_project_id: None,
            selected_thread_id: None,
        }
    }
}

impl LayoutState {
    /// Toggles sidebar visibility.
    pub fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
    }

    /// Toggles right-panel visibility without changing the active tab.
    pub fn toggle_right_panel(&mut self) {
        self.right_panel_open = !self.right_panel_open;
    }

    /// Whether the open right panel shows the surface launcher (Conn's `Open a surface` list, the
    /// items of the `+` menu) instead of a surface: it is open and has no tab. A panel with tabs
    /// shows its active one, so toggling it back open restores them.
    #[must_use]
    pub fn shows_surface_launcher(&self, open_tab_count: usize) -> bool {
        self.right_panel_open && open_tab_count == 0
    }

    /// Opens the right panel on `tab`, or closes it when `tab` is already open.
    pub fn open_panel(&mut self, tab: RightPanelTab) {
        if self.right_panel_open && self.right_panel_tab == tab {
            self.right_panel_open = false;
        } else {
            self.right_panel_tab = tab;
            self.right_panel_open = true;
        }
    }

    /// Selects a project and thread in the sidebar and main pane.
    pub fn select_thread(&mut self, project_id: impl Into<String>, thread_id: impl Into<String>) {
        self.selected_project_id = Some(project_id.into());
        self.selected_thread_id = Some(thread_id.into());
    }

    /// Sets `sidebar_width`, clamping to `200.0..=480.0`. Non-finite inputs are ignored.
    pub fn set_sidebar_width(&mut self, width: f32) {
        if width.is_finite() {
            self.sidebar_width = width.clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        }
    }

    /// Sets `right_panel_width`, clamping to `RIGHT_PANEL_MIN_WIDTH..=RIGHT_PANEL_MAX_WIDTH`. Non-finite inputs are ignored.
    pub fn set_right_panel_width(&mut self, width: f32) {
        if width.is_finite() {
            self.right_panel_width = width.clamp(RIGHT_PANEL_MIN_WIDTH, RIGHT_PANEL_MAX_WIDTH);
        }
    }

    /// Clamps both `sidebar_width` and `right_panel_width` to their valid ranges.
    pub fn clamp_widths(&mut self) {
        self.sidebar_width = clamp_or_default(
            self.sidebar_width,
            SIDEBAR_MIN_WIDTH,
            SIDEBAR_MAX_WIDTH,
            SIDEBAR_DEFAULT_WIDTH,
        );
        self.right_panel_width = clamp_or_default(
            self.right_panel_width,
            RIGHT_PANEL_MIN_WIDTH,
            RIGHT_PANEL_MAX_WIDTH,
            RIGHT_PANEL_DEFAULT_WIDTH,
        );
    }
}

/// What the chat and the right panel need to the right of the thread sidebar
/// (`THREAD_MAIN_CONTENT_MIN_WIDTH`, `threadSidebarWidth.ts`).
pub const MAIN_CONTENT_MIN_WIDTH: f32 = 640.0;
/// The chat column's least width beside an open right panel. Conn for Mac lays the thread out
/// narrow at this width (`conn-app`'s `chat::CHAT_NARROW_MAX_WIDTH_PX`).
pub const CHAT_BESIDE_PANEL_MIN_WIDTH: f32 = 280.0;
/// The right panel's widest share of the window (`PREVIEW_PANEL_MAX_WIDTH_FRACTION`).
const RIGHT_PANEL_MAX_WINDOW_FRACTION: f32 = 0.7;

/// How wide the thread sidebar may be in a window `viewport_w` wide with the rail `rail_w` wide:
/// the rest must keep `MAIN_CONTENT_MIN_WIDTH` (`resolveThreadSidebarMaximumWidth`). The right
/// panel does not count: it is part of that rest and gives way (`shouldAcceptWidth`).
#[must_use]
pub fn sidebar_max_width(viewport_w: f32, rail_w: f32) -> f32 {
    (viewport_w - rail_w - MAIN_CONTENT_MIN_WIDTH).clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
}

/// How wide the right panel may be with `left_w` of rail, sidebar and seams beside it
/// (`getPreviewPanelMaxWidth`): at most 70% of the window and leaving the chat
/// `CHAT_BESIDE_PANEL_MIN_WIDTH`. Where both do not fit, the panel gives way first: it is then
/// drawn under its own `RIGHT_PANEL_MIN_WIDTH`.
#[must_use]
pub fn right_panel_max_width(viewport_w: f32, left_w: f32) -> f32 {
    let by_fraction = (viewport_w * RIGHT_PANEL_MAX_WINDOW_FRACTION).floor();
    let by_chat = (viewport_w - left_w).floor() - CHAT_BESIDE_PANEL_MIN_WIDTH;
    // No fixed cap beyond the window's.
    by_fraction.max(RIGHT_PANEL_MIN_WIDTH).min(by_chat).max(0.0)
}

impl LayoutState {
    /// A sidebar seam drag: the width `wanted` by the pointer, held between the minimum and
    /// what the window allows. `rail_w` is the workspace rail beside the sidebar.
    pub fn drag_sidebar_width(&mut self, wanted: f32, viewport_w: f32, rail_w: f32) {
        if wanted.is_finite() {
            let max = sidebar_max_width(viewport_w, rail_w);
            self.sidebar_width = wanted.clamp(SIDEBAR_MIN_WIDTH, max);
        }
    }

    /// A right-panel seam drag: the width `wanted` by the pointer, held between the minimum and
    /// what the window leaves beside the chat. `left_w` is everything else the window draws in
    /// that row: the rail and the sidebar when they are open, and any seams
    /// (`right_panel_max_width`).
    pub fn drag_right_panel_width(&mut self, wanted: f32, viewport_w: f32, left_w: f32) {
        if wanted.is_finite() {
            let max = right_panel_max_width(viewport_w, left_w);
            self.right_panel_width = wanted.max(RIGHT_PANEL_MIN_WIDTH).min(max);
        }
    }
}

fn clamp_or_default(value: f32, min: f32, max: f32, default: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        default
    }
}

#[cfg(test)]
mod surface_tests {
    use super::*;

    #[test]
    fn file_surfaces_title_by_base_name() {
        assert_eq!(
            PanelSurface::file_title("crates/conn-app/src/main.rs"),
            "main.rs"
        );
        assert_eq!(PanelSurface::file_title("Cargo.toml"), "Cargo.toml");
        let surface = PanelSurface::File("docs/status.md".into());
        assert_eq!(surface.kind(), RightPanelTab::File);
        assert_eq!(surface.file_path(), Some("docs/status.md"));
        assert_eq!(PanelSurface::Kind(RightPanelTab::Diff).file_path(), None);
    }

    #[test]
    fn opening_the_right_panel_with_no_tabs_shows_the_launcher() {
        let mut layout = LayoutState::default();
        // Closed: nothing shows, tabs or not.
        assert!(!layout.shows_surface_launcher(0));
        assert!(!layout.shows_surface_launcher(2));
        layout.toggle_right_panel();
        // Open with no tab: the launcher, never Files by default.
        assert!(layout.shows_surface_launcher(0));
        // Open with tabs: the active tab shows.
        assert!(!layout.shows_surface_launcher(1));
        // Closing and reopening a panel that has tabs restores them, with no launcher.
        layout.toggle_right_panel();
        layout.toggle_right_panel();
        assert!(!layout.shows_surface_launcher(3));
    }

    #[test]
    fn file_is_not_in_the_add_menu() {
        assert!(!RightPanelTab::MENU_ORDER.contains(&RightPanelTab::File));
        assert_eq!(RightPanelTab::from_menu_shortcut(""), None);
    }

    #[test]
    fn right_panel_tab_serialization_is_backwards_compatible_and_supports_addons() {
        let cases = [
            (RightPanelTab::Files, "\"files\""),
            (RightPanelTab::Diff, "\"diff\""),
            (RightPanelTab::Terminal, "\"terminal\""),
            (RightPanelTab::Browser, "\"browser\""),
            (RightPanelTab::Database, "\"database\""),
            (RightPanelTab::Device, "\"device\""),
            (RightPanelTab::File, "\"file\""),
            (
                RightPanelTab::Addon("api-addon".to_owned()),
                "\"addon:api-addon\"",
            ),
        ];
        for (tab, expected_json) in cases {
            let encoded = serde_json::to_string(&tab).expect("serialize tab");
            assert_eq!(encoded, expected_json, "serialize {tab:?}");
            let decoded: RightPanelTab =
                serde_json::from_str(expected_json).expect("deserialize tab");
            assert_eq!(decoded, tab, "deserialize {expected_json}");
        }
        // Every retired pull request surface reads as Mission Control and is never written again.
        for legacy in ["pull-request", "pull-requests", "addon:pull-request-addon"] {
            let tab = RightPanelTab::from_serialized_str(legacy).expect(legacy);
            assert_eq!(tab.addon_id(), Some(MISSION_CONTROL_ADDON_ID), "{legacy}");
            assert_eq!(tab.as_serialized_str(), "addon:orbit", "{legacy}");
        }
        assert_eq!(RightPanelTab::from_menu_shortcut("p"), None);
        assert!(
            serde_json::from_str::<RightPanelTab>("\"addon:\"").is_err(),
            "empty addon id must fail deserialization"
        );
        assert!(
            serde_json::from_str::<RightPanelTab>("\"unknown-tab\"").is_err(),
            "unknown tab must fail deserialization"
        );
        assert_eq!(
            RightPanelTab::Addon("demo".to_owned()).addon_id(),
            Some("demo")
        );
        assert_eq!(RightPanelTab::Files.addon_id(), None);
        assert_eq!(RightPanelTab::Addon("demo".to_owned()).menu_shortcut(), "");
    }

    #[test]
    fn retired_builtins_restore_as_one_canonical_addon_identity() {
        for (legacy, id, shortcut) in [
            ("api", API_ADDON_ID, "R"),
            ("mcp", MCP_ADDON_ID, "I"),
            ("linked-items", LINKED_ITEMS_ADDON_ID, "L"),
        ] {
            let canonical = RightPanelTab::Addon(id.to_owned());
            let decoded: RightPanelTab =
                serde_json::from_str(&format!("\"{legacy}\"")).expect("decode legacy tab");
            assert_eq!(decoded, canonical, "legacy `{legacy}`");
            // A restart re-saves the canonical add-on form and restores the same identity.
            let saved = serde_json::to_string(&decoded).expect("encode tab");
            assert_eq!(saved, format!("\"addon:{id}\""));
            let restored: RightPanelTab = serde_json::from_str(&saved).expect("decode saved tab");
            assert_eq!(restored, canonical);
            assert_eq!(canonical.menu_shortcut(), shortcut);
            // The add-on is not a built-in: no menu row and no built-in shortcut.
            assert!(!RightPanelTab::MENU_ORDER.contains(&canonical));
            assert_eq!(RightPanelTab::from_menu_shortcut(shortcut), None);
        }
    }

    #[test]
    fn retired_tasks_surface_decodes_as_the_retired_tasks_addon() {
        let retired = RightPanelTab::Addon(RETIRED_TASKS_ADDON_ID.to_owned());
        for raw in ["\"tasks\"", "\"addon:tasks-addon\""] {
            let decoded: RightPanelTab = serde_json::from_str(raw).expect("decode retired tab");
            assert_eq!(decoded, retired, "retired `{raw}`");
        }
        assert_eq!(retired.menu_shortcut(), "");
        assert!(!RightPanelTab::MENU_ORDER.contains(&retired));
        // `K` now belongs to the Mission Control add-on, which resolves against the catalog.
        let mission_control = RightPanelTab::Addon(MISSION_CONTROL_ADDON_ID.to_owned());
        assert_eq!(mission_control.menu_shortcut(), "K");
        assert_eq!(RightPanelTab::from_menu_shortcut("k"), None);
    }

    #[test]
    fn menu_order_lists_only_real_builtins() {
        assert_eq!(RightPanelTab::MENU_ORDER.len(), 6);
        assert!(
            RightPanelTab::MENU_ORDER
                .iter()
                .all(|tab| tab.addon_id().is_none() && *tab != RightPanelTab::File)
        );
    }
}

#[cfg(test)]
mod width_tests {
    use super::*;

    const RAIL: f32 = 54.0;

    #[test]
    fn the_sidebar_may_grow_until_the_rest_has_640() {
        assert_eq!(SIDEBAR_MIN_WIDTH, 208.0);
        assert_eq!(sidebar_max_width(1440.0, RAIL), SIDEBAR_MAX_WIDTH);
        // 1000 - 54 - 640 = 306.
        assert_eq!(sidebar_max_width(1000.0, RAIL), 306.0);
        // A window too narrow for it leaves the minimum, not less.
        assert_eq!(sidebar_max_width(700.0, RAIL), SIDEBAR_MIN_WIDTH);
    }

    #[test]
    fn an_open_right_panel_does_not_stop_the_sidebar_growing() {
        let mut layout = LayoutState {
            right_panel_open: true,
            right_panel_width: 600.0,
            sidebar_width: 233.0,
            ..LayoutState::default()
        };
        layout.drag_sidebar_width(300.0, 1440.0, RAIL);
        assert_eq!(layout.sidebar_width, 300.0);
        layout.drag_sidebar_width(900.0, 1440.0, RAIL);
        assert_eq!(layout.sidebar_width, SIDEBAR_MAX_WIDTH);
        layout.drag_sidebar_width(10.0, 1440.0, RAIL);
        assert_eq!(layout.sidebar_width, SIDEBAR_MIN_WIDTH);
        layout.drag_sidebar_width(f32::NAN, 1440.0, RAIL);
        assert_eq!(
            layout.sidebar_width, SIDEBAR_MIN_WIDTH,
            "a bad value changes nothing"
        );
    }

    #[test]
    fn the_right_panel_may_grow_until_the_chat_has_280_or_it_takes_70_percent() {
        // 1300 - 287 - 280 = 733, under 70% of 1300 (910).
        assert_eq!(right_panel_max_width(1300.0, 287.0), 733.0);
        // 1440 - 287 - 280 = 873, under 70% of 1440 (1008).
        assert_eq!(right_panel_max_width(1440.0, 287.0), 873.0);
        // A wide window: the 70% cap binds.
        assert_eq!(right_panel_max_width(1600.0, 100.0), 1120.0);
        // No room for both minimums (Conn for Mac's smallest window, beside a 208 sidebar and two
        // gaps): the chat keeps its 280 and the panel gets the rest, whatever is asked.
        assert_eq!(right_panel_max_width(760.0, 216.0), 264.0);
        let mut layout = LayoutState::default();
        for wanted in [100.0, 300.0, 900.0] {
            layout.drag_right_panel_width(wanted, 760.0, 216.0);
            assert_eq!(layout.right_panel_width, 264.0);
        }
        assert_eq!(right_panel_max_width(200.0, 216.0), 0.0);
        // A wide display: no fixed cap, 70% of a 3008 window (Nick's) is 2105.
        assert_eq!(right_panel_max_width(3008.0, 280.0), 2105.0);
    }

    #[test]
    fn dragging_the_right_panel_wider_never_snaps_it_narrower() {
        let mut layout = LayoutState {
            sidebar_width: 233.0,
            right_panel_width: 600.0,
            ..LayoutState::default()
        };
        let left = RAIL + layout.sidebar_width;
        layout.drag_right_panel_width(680.0, 1440.0, left);
        assert_eq!(layout.right_panel_width, 680.0);
        // 1440 - (54 + 233) - 280 = 873: the chat keeps 280.
        layout.drag_right_panel_width(2000.0, 1440.0, left);
        assert_eq!(layout.right_panel_width, 873.0);
        layout.drag_right_panel_width(100.0, 1440.0, left);
        assert_eq!(layout.right_panel_width, RIGHT_PANEL_MIN_WIDTH);
    }

    #[test]
    fn a_width_past_the_chat_limit_stops_at_it_and_a_narrower_one_is_taken_as_is() {
        let mut layout = LayoutState {
            sidebar_width: 233.0,
            right_panel_width: 600.0,
            ..LayoutState::default()
        };
        let left = RAIL + layout.sidebar_width;
        // Far past the limit, the panel stops where the chat has 280 ...
        layout.drag_right_panel_width(1400.0, 1440.0, left);
        assert_eq!(layout.right_panel_width, 873.0);
        assert_eq!(1440.0 - left - layout.right_panel_width, 280.0);
        // ... and a width under it is taken as asked: nothing of the overshoot is kept.
        layout.drag_right_panel_width(860.0, 1440.0, left);
        assert_eq!(layout.right_panel_width, 860.0);
    }

    #[test]
    fn a_closed_sidebar_leaves_the_panel_the_whole_window() {
        let mut layout = LayoutState {
            sidebar_open: false,
            ..LayoutState::default()
        };
        // Nothing beside the chat: 70% of 1440 (1008) binds before 1440 - 280 (1160).
        layout.drag_right_panel_width(2000.0, 1440.0, 0.0);
        assert_eq!(layout.right_panel_width, 1008.0);
        // In a window 900 wide, the chat's 280 binds: 900 - 280 = 620, under 70% (630).
        layout.drag_right_panel_width(2000.0, 900.0, 0.0);
        assert_eq!(layout.right_panel_width, 620.0);
    }
}
