//! Settings route modal matching Conn's `AppRouteModal` shell design.
//!
//! Layout:
//! It is a window over the window, as `conn/tools/design-labs/lab-gpui` draws it:
//! - A frame of outer shell (`18px` corners, a line around its outside) over a dimmed scrim.
//! - A `44px` header with title, breadcrumb and close button (Escape also closes).
//! - Two of the shell's cards, `4px` from the frame and from each other: the pages, a side list
//!   under a search that stays while they scroll, and the page.
//! - A page is a column of [`controls::settings_section`] groups.

#![forbid(unsafe_code)]

pub use conn_ui::controls;
mod editor;
mod orbit_info;
pub(crate) mod passwords;
pub(crate) mod providers;
pub(crate) mod scheduled_tasks;
mod terminal;

pub use self::orbit_info::{
    LinkedEnvironmentInfo, LinkedEnvironmentState, OrbitSettingsInfo, OrbitSyncStatus,
};

use conn_client::{Connection, ConnectionStatus};
use conn_theme::{Appearance, Rgba, ShellGeometry, Tokens};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AnyElement, App, AppContext as _, BoxShadow, ClickEvent, Context, Div, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyBinding,
    KeyDownEvent, MouseButton, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, TestSupportExt as _, Window, actions,
    anchored, div, point, px, relative,
};

use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome;
use conn_ui::icons;
use conn_ui::theme::{hsla, hsla_alpha};

use self::controls::{
    kbd_cap, pill_switch, round_group_row, settings_row, settings_row_with_id, settings_section,
};
pub use self::scheduled_tasks::ScheduledTaskProjectOption;
pub(crate) use self::scheduled_tasks::{ScheduledTasksInit, ScheduledTasksView};

actions!(conn_settings, [OpenSettings]);

/// Registers the global `Cmd+,` shortcut for opening Settings.
pub fn register_keybindings(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("cmd-,", OpenSettings, None)]);
}

const MODAL_MAX_WIDTH_PX: f32 = 1040.0;
const MODAL_MAX_HEIGHT_PX: f32 = 720.0;
/// From the frame to the window's edges, at least.
const MODAL_MARGIN_PX: f32 = 24.0;
const MODAL_LINE_PX: f32 = 1.0;
const PAGE_COLUMN_PX: f32 = 720.0;
/// The list of pages takes this share of the cards' width, up to its full width.
const NAV_MAX_WIDTH_PX: f32 = 208.0;
const NAV_SHARE: f32 = 0.34;
/// From the search to the first page, and from one page to the next.
const NAV_TOP_PX: f32 = 8.0;
const NAV_ROW_GAP_PX: f32 = 2.0;
/// A page's icon has its centre under that of the search's icon, its name starts under the
/// search's text.
const NAV_ROW_PAD_PX: f32 =
    chrome::BAR_FIELD_PAD_PX + (chrome::BAR_FIELD_ICON_PX - icons::CHROME_ICON_PX) / 2.0;
const NAV_ICON_GAP_PX: f32 =
    chrome::BAR_FIELD_PAD_PX + chrome::BAR_FIELD_ICON_PX + chrome::BAR_FIELD_GAP_PX
        - NAV_ROW_PAD_PX
        - icons::CHROME_ICON_PX;

/// Sections listed in the Settings left navigation rail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPage {
    General,
    Appearance,
    Terminal,
    Editor,
    Connections,
    Providers,
    Passwords,
    ScheduledTasks,
    Keyboard,
}

const ALL_PAGES: [SettingsPage; 9] = [
    SettingsPage::General,
    SettingsPage::Appearance,
    SettingsPage::Terminal,
    SettingsPage::Editor,
    SettingsPage::Connections,
    SettingsPage::Providers,
    SettingsPage::Passwords,
    SettingsPage::ScheduledTasks,
    SettingsPage::Keyboard,
];

impl SettingsPage {
    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Terminal => "Terminal",
            Self::Editor => "Editor",
            Self::Connections => "Connections",
            Self::Providers => "Providers",
            Self::Passwords => "Passwords",
            Self::ScheduledTasks => "Scheduled tasks",
            Self::Keyboard => "Keyboard",
        }
    }

    fn icon_element(self, color: gpui_kit::Hsla) -> AnyElement {
        match self {
            Self::Passwords => {
                icons::concept("superhero/key.svg", icons::CHROME_ICON_PX, color).into_any_element()
            }
            Self::General => icons::chrome(IconName::SlidersHorizontal, color).into_any_element(),
            Self::Appearance => icons::chrome(IconName::Palette, color).into_any_element(),
            Self::Terminal => icons::chrome(IconName::SquareTerminal, color).into_any_element(),
            Self::Editor => icons::chrome(IconName::File, color).into_any_element(),
            Self::Connections => icons::chrome(IconName::Plug, color).into_any_element(),
            Self::Providers => icons::chrome(IconName::Bot, color).into_any_element(),
            Self::ScheduledTasks => icons::chrome(IconName::Clock, color).into_any_element(),
            Self::Keyboard => icons::chrome(IconName::Keyboard, color).into_any_element(),
        }
    }
}

/// Connection metadata displayed on the Connections settings page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsConnectionInfo {
    pub server_label: Option<String>,
    pub server_url: Option<String>,
    pub status: Option<ConnectionStatus>,
}

/// Events emitted by [`SettingsModal`] for `ConnMacApp` to handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsEvent {
    ApplyTheme(String),
    ReduceTransparency(bool),
    PersistComposerContextStrip(bool),
    OrbitSyncNow,
    OrbitBindProfile(i64),
    OrbitCreateProfile(String),
    OrbitForcePush,
    OrbitForcePull,
    OrbitRestoreBackup,
    OrbitConnectTarget(String),
    OrbitWakeInstance {
        instance_id: i64,
        server_id: String,
    },
    /// Conn's per-environment switch on a linked environment (`setEnabled`).
    LinkedEnvironmentEnabled {
        environment_id: String,
        enabled: bool,
    },
    /// Links an Orbit Instance's server, or stops choosing it.
    LinkInstance {
        server_id: String,
        linked: bool,
    },
    OrbitToggleSyncWorkspaces(bool),
    OrbitToggleSyncAppearance(bool),
    OrbitToggleSyncDesktopSettings(bool),
    /// General → "Reload updates when idle": this device's opt-in to swapping in an installed
    /// update by itself while nothing is going on (off by default).
    AutoReloadWhenIdle(bool),
    Close,
}

#[derive(Clone, Debug)]
struct ThemeOption {
    id: String,
    name: String,
    appearance: Appearance,
    from_orbit: bool,
    bg: Rgba,
    sidebar: Rgba,
    primary: Rgba,
    accent: Rgba,
}

fn build_theme_options(custom_themes: &[conn_theme::ThemeDefinition]) -> Vec<ThemeOption> {
    let mut out: Vec<ThemeOption> = conn_theme::builtin_themes()
        .into_iter()
        .map(|theme| {
            let derived = Tokens::derive(&theme);
            ThemeOption {
                id: theme.id,
                name: theme.name,
                appearance: theme.appearance,
                from_orbit: false,
                bg: derived.background,
                sidebar: derived.sidebar,
                primary: derived.primary,
                accent: derived.accent,
            }
        })
        .collect();
    for theme in custom_themes {
        let derived = Tokens::derive(theme);
        out.push(ThemeOption {
            id: theme.id.clone(),
            name: theme.name.clone(),
            appearance: theme.appearance,
            from_orbit: true,
            bg: derived.background,
            sidebar: derived.sidebar,
            primary: derived.primary,
            accent: derived.accent,
        });
    }
    out
}

/// Settings route modal entity.
pub struct SettingsModal {
    tokens: Tokens,
    geometry: ShellGeometry,
    active_page: SettingsPage,
    active_theme_id: String,
    reduce_transparency: bool,
    persist_composer_context_strip: bool,
    /// This device's idle auto-reload opt-in, as `conn-app` last saved it (off by default).
    auto_reload_when_idle: bool,
    connection: SettingsConnectionInfo,
    orbit: OrbitSettingsInfo,
    themes: Vec<ThemeOption>,
    search_input: Entity<InputState>,
    _search_sub: Subscription,
    new_profile_input: Entity<InputState>,
    /// Settings → Terminal: the font family text field.
    terminal_family_input: Entity<InputState>,
    editor_family_input: Entity<InputState>,
    _editor_family_sub: Subscription,
    _terminal_family_sub: Subscription,
    /// Settings → Terminal: the font weight slider and dropdown (`terminal.rs`).
    terminal_weight: terminal::TerminalWeightUi,
    show_stopped_instances: bool,
    operator_url_input: Entity<InputState>,
    operator_saved_notice: Option<String>,
    scheduled_tasks: Entity<ScheduledTasksView>,
    providers: Entity<providers::ProvidersView>,
    passwords: Entity<passwords::PasswordsView>,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
}

impl std::fmt::Debug for SettingsModal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsModal")
            .field("active_page", &self.active_page)
            .field("active_theme_id", &self.active_theme_id)
            .field("reduce_transparency", &self.reduce_transparency)
            .finish()
    }
}

impl EventEmitter<SettingsEvent> for SettingsModal {}

impl Focusable for SettingsModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsModal {
    /// Creates the Settings route modal and focuses it so Escape closes cleanly.
    #[expect(
        clippy::too_many_arguments,
        reason = "initializes modal with theme, transparency, connection, Orbit sync, and custom themes"
    )]
    #[must_use]
    pub fn new(
        active_theme_id: impl Into<String>,
        tokens: Tokens,
        reduce_transparency: bool,
        persist_composer_context_strip: bool,
        connection: SettingsConnectionInfo,
        live_connection: Option<Connection>,
        projects: Vec<ScheduledTaskProjectOption>,
        default_model: (Option<String>, String),
        orbit: OrbitSettingsInfo,
        custom_themes: &[conn_theme::ThemeDefinition],
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let themes = build_theme_options(custom_themes);

        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));
        let search_sub = cx.subscribe(&search_input, |_this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });

        let editor_family_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(conn_ui::theme::MONO_FONT)
                .default_value(conn_panel_files::editor_settings::current(cx).font_family)
        });
        let editor_family_sub = cx.subscribe(
            &editor_family_input,
            |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let family = input.read(cx).value().to_string();
                    conn_panel_files::editor_settings::update(cx, &this.tokens, |s| {
                        s.font_family = family
                    });
                }
            },
        );

        let terminal_family = conn_panel_terminal::settings::current(cx).font_family;
        let terminal_family_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Theme monospace font")
                .default_value(terminal_family)
        });
        let terminal_family_sub = cx.subscribe(
            &terminal_family_input,
            |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let family = input.read(cx).value().to_string();
                    conn_panel_terminal::settings::update(cx, |s| s.font_family = family);
                    // The new family has its own weights: a new slider range.
                    this.terminal_weight.rebuild(cx);
                }
            },
        );

        let operator_cfg = conn_desktop::operator::OperatorConfig::load_effective();
        let operator_url = operator_cfg.base_url;
        let operator_url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(conn_desktop::operator::DEFAULT_OPERATOR_URL)
                .default_value(operator_url)
        });
        let provider_connection = live_connection.clone();
        let passwords_connection = live_connection.clone();
        let provider_environment = connection
            .server_label
            .clone()
            .unwrap_or_else(|| "this environment".to_owned());
        let new_profile_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("New profile name"));

        let geometry = ShellGeometry::default();
        let scheduled_tokens = tokens.clone();
        let scheduled_url = connection.server_url.clone();
        let (default_instance_id, default_model_slug) = default_model;
        let scheduled_tasks = cx.new(|cx| {
            ScheduledTasksView::new(
                ScheduledTasksInit {
                    tokens: scheduled_tokens,
                    geometry,
                    connection: live_connection,
                    server_url: scheduled_url,
                    projects: projects.clone(),
                    default_instance_id,
                    default_model: default_model_slug,
                },
                cx,
            )
        });

        let providers = cx.new(|_| {
            providers::ProvidersView::new(providers::ProvidersInit {
                tokens: tokens.clone(),
                geometry,
                connection: provider_connection,
                environment_label: provider_environment,
            })
        });

        let passwords_tokens = tokens.clone();
        let passwords = cx.new(|_| {
            passwords::PasswordsView::new(passwords_tokens, geometry, passwords_connection)
        });

        Self {
            tokens,
            geometry,
            active_page: SettingsPage::Appearance,
            active_theme_id: active_theme_id.into(),
            reduce_transparency,
            persist_composer_context_strip,
            auto_reload_when_idle: false,
            connection,
            orbit,
            themes,
            search_input,
            _search_sub: search_sub,
            new_profile_input,
            editor_family_input,
            _editor_family_sub: editor_family_sub,
            terminal_family_input,
            _terminal_family_sub: terminal_family_sub,
            terminal_weight: terminal::TerminalWeightUi::new(cx),
            show_stopped_instances: false,
            operator_url_input,
            operator_saved_notice: None,
            scheduled_tasks,
            providers,
            passwords,
            focus_handle,
            scroll: ScrollHandle::new(),
        }
    }

    /// The live provider catalog, for the Providers page.
    pub fn set_server_config(
        &mut self,
        config: std::sync::Arc<conn_state::providers::ServerConfigState>,
        cx: &mut Context<'_, Self>,
    ) {
        self.passwords.update(cx, |view, cx| {
            view.set_server_config(std::sync::Arc::clone(&config), cx);
        });
        self.providers
            .update(cx, |view, cx| view.set_server_config(config, cx));
    }

    /// `Open provider setup`: the Providers page with `instance_id`'s Account row open.
    pub fn focus_provider(&mut self, instance_id: String, cx: &mut Context<'_, Self>) {
        self.providers
            .update(cx, |view, cx| view.focus_provider(instance_id, cx));
        self.select_page(SettingsPage::Providers, cx);
    }

    /// Updates Orbit sync status, Nodes/Instances fleet, profiles, prefs, and custom themes live.
    pub fn set_orbit_state(
        &mut self,
        connection: SettingsConnectionInfo,
        live_connection: Option<Connection>,
        projects: Vec<ScheduledTaskProjectOption>,
        orbit: OrbitSettingsInfo,
        custom_themes: &[conn_theme::ThemeDefinition],
        cx: &mut Context<'_, Self>,
    ) {
        let url_changed = self.connection.server_url != connection.server_url;
        if url_changed {
            let environment = connection
                .server_label
                .clone()
                .unwrap_or_else(|| "this environment".to_owned());
            let provider_connection = live_connection.clone();
            let passwords_connection = provider_connection.clone();
            self.passwords
                .update(cx, |view, cx| view.set_connection(passwords_connection, cx));
            self.providers.update(cx, |view, cx| {
                view.set_connection(provider_connection, environment, cx);
            });
        }
        self.connection = connection;
        self.orbit = orbit;
        self.themes = build_theme_options(custom_themes);
        if url_changed {
            let server_url = self.connection.server_url.clone();
            self.scheduled_tasks.update(cx, |view, cx| {
                view.set_connection(live_connection, server_url, projects, cx);
            });
        }
        cx.notify();
    }

    /// Updates the modal's active theme id and derived tokens after a live theme switch.
    pub fn set_tokens(
        &mut self,
        theme_id: impl Into<String>,
        tokens: Tokens,
        cx: &mut Context<'_, Self>,
    ) {
        self.active_theme_id = theme_id.into();
        self.tokens = tokens.clone();
        self.scheduled_tasks.update(cx, |view, cx| {
            view.set_tokens(tokens.clone(), cx);
        });
        self.passwords
            .update(cx, |view, cx| view.set_tokens(tokens.clone(), cx));
        self.providers
            .update(cx, |view, cx| view.set_tokens(tokens, cx));
        cx.notify();
    }

    /// Switches the active Settings page.
    pub fn select_page(&mut self, page: SettingsPage, cx: &mut Context<'_, Self>) {
        self.active_page = page;
        self.scroll.scroll_to_item(0);
        if page == SettingsPage::Passwords {
            self.passwords.update(cx, |view, cx| view.on_open(cx));
        }
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<'_, Self>) {
        cx.emit(SettingsEvent::Close);
    }

    fn select_theme(&mut self, theme_id: String, cx: &mut Context<'_, Self>) {
        self.active_theme_id = theme_id.clone();
        cx.emit(SettingsEvent::ApplyTheme(theme_id));
        cx.notify();
    }

    fn save_operator_config(&mut self, cx: &mut Context<'_, Self>) {
        let base_url = self.operator_url_input.read(cx).value().trim().to_owned();
        let cfg = conn_desktop::operator::OperatorConfig {
            base_url: if base_url.is_empty() {
                conn_desktop::operator::DEFAULT_OPERATOR_URL.to_owned()
            } else {
                base_url
            },
            token: None,
        };
        self.operator_saved_notice = match cfg.save_default() {
            Ok(()) => Some("Saved".to_owned()),
            Err(err) => Some(format!("Save failed: {err}")),
        };
        cx.notify();
    }

    fn toggle_reduce_transparency(&mut self, cx: &mut Context<'_, Self>) {
        self.reduce_transparency = !self.reduce_transparency;
        cx.emit(SettingsEvent::ReduceTransparency(self.reduce_transparency));
        cx.notify();
    }

    /// Shows this device's saved idle auto-reload opt-in.
    pub fn set_auto_reload_when_idle(&mut self, enabled: bool, cx: &mut Context<'_, Self>) {
        if self.auto_reload_when_idle != enabled {
            self.auto_reload_when_idle = enabled;
            cx.notify();
        }
    }

    /// The idle auto-reload switch as shown.
    #[must_use]
    pub fn auto_reload_when_idle(&self) -> bool {
        self.auto_reload_when_idle
    }

    /// Flips the idle auto-reload opt-in and tells `conn-app`, which saves it.
    pub fn toggle_auto_reload_when_idle(&mut self, cx: &mut Context<'_, Self>) {
        self.auto_reload_when_idle = !self.auto_reload_when_idle;
        cx.emit(SettingsEvent::AutoReloadWhenIdle(
            self.auto_reload_when_idle,
        ));
        cx.notify();
    }

    fn toggle_persist_composer_context_strip(&mut self, cx: &mut Context<'_, Self>) {
        self.persist_composer_context_strip = !self.persist_composer_context_strip;
        cx.emit(SettingsEvent::PersistComposerContextStrip(
            self.persist_composer_context_strip,
        ));
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let fg = hsla(self.tokens.foreground);
        let muted = hsla(chrome::muted_on_outer_shell(
            &self.tokens,
            self.tokens.muted_foreground,
        ));
        let close_hover = hsla(self.tokens.shell_header_control_hover);
        let inset = self.geometry.shell_inset_px;

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(self.geometry.header_height_px))
            .flex_shrink_0()
            .pl(px(inset + 20.0))
            .pr(px(inset + self.geometry.workspace_controls_right_px))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(14.0))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child("Settings"),
                    )
                    .child(div().text_color(muted).child("/"))
                    .child(div().text_color(muted).child(self.active_page.label())),
            )
            .child(
                div()
                    .id("conn-settings-close")
                    .a11y_button("settings.close", "Close settings")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(chrome::BAR_CONTROL_PX))
                    .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
                    .cursor_pointer()
                    .hover(move |s| s.bg(close_hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.close(cx);
                    }))
                    .child(icons::chrome(IconName::X, muted))
                    .test_support(),
            )
    }

    /// One of the modal's two cards: the surface and corners of the window's.
    fn card(&self) -> Div {
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .rounded(px(self.geometry.shell_corner_px))
            .bg(hsla(chrome::card_solid_fill(&self.tokens)))
    }

    fn render_nav(&self, window: &Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let fg = hsla(self.tokens.sidebar_foreground);
        let hover_bg = chrome::hover_fill(&self.tokens);
        let selected_bg = chrome::selected_fill(&self.tokens);
        let searching = !self.needle(cx).is_empty();

        // Half of the gap belongs to the row on either side of it, so the pointer is always on one.
        let half_gap = NAV_ROW_GAP_PX / 2.0;
        let mut rows = div()
            .id("conn-settings-pages")
            .test_support()
            .a11y_group("settings.pages", "Settings pages")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .px(px(chrome::BAR_INSET_PX))
            .pt(px(NAV_TOP_PX - chrome::BAR_INSET_PX - half_gap))
            .mb(px(chrome::CARD_LIST_CLEAR_PX - half_gap));
        for (idx, page) in ALL_PAGES.into_iter().enumerate() {
            let active = !searching && self.active_page == page;
            let nav_ax_id = SharedString::from(format!(
                "settings.nav.{}",
                page.label().to_ascii_lowercase()
            ));
            let group = nav_ax_id.clone();
            let mut shape = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(NAV_ICON_GAP_PX))
                .w_full()
                .h(px(chrome::BAR_CONTROL_PX))
                .pl(px(NAV_ROW_PAD_PX))
                .pr(px(chrome::BAR_FIELD_PAD_PX))
                .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
                .child(page.icon_element(fg))
                .child(div().flex_1().min_w_0().truncate().child(page.label()));
            shape = if active {
                shape.bg(selected_bg)
            } else {
                shape.group_hover(group.clone(), move |s| s.bg(hover_bg))
            };
            rows = rows.child(
                div()
                    .id(("conn-settings-nav", idx))
                    .test_support()
                    .a11y_tab(nav_ax_id, page.label(), active)
                    .group(group)
                    .flex_shrink_0()
                    .w_full()
                    .py(px(half_gap))
                    .cursor_pointer()
                    .text_size(px(self.geometry.ui_font_size_px))
                    .line_height(px(self.geometry.ui_line_height_px))
                    .text_color(fg)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        // A search shows its results in place of the page.
                        this.clear_search(window, cx);
                        this.select_page(page, cx);
                    }))
                    .child(shape),
            );
        }

        self.card()
            .id("conn-settings-nav-card")
            .test_support()
            .w(relative(NAV_SHARE))
            .max_w(px(NAV_MAX_WIDTH_PX))
            .flex_shrink_0()
            .child(chrome::bar_row(&self.tokens).child(self.render_search(window, cx)))
            .child(rows)
    }

    fn render_search(&self, window: &Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let muted = hsla(self.tokens.muted_foreground);
        let focused = self.search_input.focus_handle(cx).is_focused(window);
        let has_text = !self.search_input.read(cx).value().is_empty();
        let clear = has_text.then(|| {
            chrome::bar_button(
                "conn-settings-search-clear",
                &self.tokens,
                chrome::BarButtonState::Idle,
            )
            .test_support()
            .a11y_button("settings.search.clear", "Clear search")
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.clear_search(window, cx);
                this.focus_search(window, cx);
            }))
            .child(icons::concept("superhero/close.svg", 12.0, muted))
            .into_any_element()
        });
        chrome::bar_field(
            &self.tokens,
            focused,
            "superhero/search.svg",
            chrome::bar_input(&self.search_input),
            clear,
        )
        .id("conn-settings-search")
        .test_support()
        .a11y(gpui_kit::Role::Search, "settings.search", "Search settings")
        .cursor_text()
        .text_color(hsla(self.tokens.foreground))
        // A press beside the text lands in it too.
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                window.prevent_default();
                this.focus_search(window, cx);
            }),
        )
    }

    /// What is searched for, or nothing.
    fn needle(&self, cx: &App) -> String {
        self.search_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase()
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.search_input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
        });
        cx.notify();
    }

    fn focus_search(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.search_input
            .update(cx, |state, cx| state.focus(window, cx));
    }

    fn render_content(&self, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let needle = self.needle(cx);
        let page_content: AnyElement = if !needle.is_empty() {
            self.render_search_results(&needle, cx)
        } else {
            match self.active_page {
                SettingsPage::General => self.render_general_page(cx),
                SettingsPage::Appearance => self.render_appearance_page(cx),
                SettingsPage::Terminal => self.render_terminal_page(cx),
                SettingsPage::Editor => self.render_editor_page(cx),
                SettingsPage::Connections => self.render_connections_page(cx),
                SettingsPage::Providers => self.providers.clone().into_any_element(),
                SettingsPage::Passwords => self.passwords.clone().into_any_element(),
                SettingsPage::ScheduledTasks => self.scheduled_tasks.clone().into_any_element(),
                SettingsPage::Keyboard => self.render_keyboard_page(),
            }
        };

        self.card()
            .id("conn-settings-content")
            .test_support()
            .a11y_group("settings.page", "Settings page")
            .flex_1()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .w_full()
                    .max_w(px(PAGE_COLUMN_PX))
                    .px(px(28.0))
                    .pt(px(20.0))
                    .pb(px(32.0))
                    .child(page_content),
            )
    }

    fn render_general_page(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let muted = hsla(self.tokens.muted_foreground_raised);
        let entity = cx.entity();
        let auto_reload_switch = pill_switch(
            "conn-settings-auto-reload-when-idle",
            self.auto_reload_when_idle,
            &self.tokens,
            move |_window, cx| {
                entity.update(cx, |this, cx| this.toggle_auto_reload_when_idle(cx));
            },
        );
        let rows = vec![
            settings_row(
                "Reload updates when idle",
                Some(
                    "Swap in an installed update by itself once Conn has been idle, with no \
                     terminal, query, stream, dictation or agent request running. Off by \
                     default; the update button always works.",
                ),
                auto_reload_switch.into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
            settings_row(
                "Application",
                Some("Conn native desktop shell powered by Rust and GPUI."),
                div()
                    .text_size(px(self.geometry.ui_font_size_px))
                    .line_height(px(self.geometry.ui_line_height_px))
                    .text_color(muted)
                    .child("conn-gpui")
                    .into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
            settings_row(
                "Interface typography",
                Some("13px sans UI scale with tabular numerals for metadata."),
                div()
                    .text_size(px(self.geometry.ui_font_size_px))
                    .line_height(px(self.geometry.ui_line_height_px))
                    .text_color(muted)
                    .child("13px / 20px")
                    .into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
        ];

        settings_section("General", rows, &self.tokens, &self.geometry).into_any_element()
    }

    fn render_appearance_page(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let orbit_rows = self.render_theme_rows(|t| t.from_orbit, cx);
        let of = |appearance| move |t: &ThemeOption| !t.from_orbit && t.appearance == appearance;
        let dark_rows = self.render_theme_rows(of(Appearance::Dark), cx);
        let light_rows = self.render_theme_rows(of(Appearance::Light), cx);

        let entity = cx.entity();
        let reduce_switch = pill_switch(
            "conn-settings-reduce-transparency",
            self.reduce_transparency,
            &self.tokens,
            move |_window, cx| {
                entity.update(cx, |this, cx| this.toggle_reduce_transparency(cx));
            },
        );
        let entity_strip = cx.entity();
        let context_strip_switch = pill_switch(
            "conn-settings-persist-composer-context",
            self.persist_composer_context_strip,
            &self.tokens,
            move |_window, cx| {
                entity_strip.update(cx, |this, cx| {
                    this.toggle_persist_composer_context_strip(cx)
                });
            },
        );

        let window_rows = vec![
            settings_row(
                "Reduce transparency",
                Some("Use opaque card surfaces instead of translucent frosted fills."),
                reduce_switch.into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
            settings_row(
                "Keep composer context visible",
                Some("Keep branch and worktree controls below the composer after a thread starts."),
                context_strip_switch.into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
        ];

        let mut col = div().flex().flex_col().w_full().gap(px(20.0));
        if !orbit_rows.is_empty() {
            col = col.child(settings_section(
                "From Orbit profile",
                orbit_rows,
                &self.tokens,
                &self.geometry,
            ));
        }
        col.child(settings_section(
            "Dark themes",
            dark_rows,
            &self.tokens,
            &self.geometry,
        ))
        .child(settings_section(
            "Light themes",
            light_rows,
            &self.tokens,
            &self.geometry,
        ))
        .child(settings_section(
            "Window",
            window_rows,
            &self.tokens,
            &self.geometry,
        ))
        .into_any_element()
    }

    fn render_search_results(&self, needle: &str, cx: &mut Context<'_, Self>) -> AnyElement {
        let mut sections: Vec<AnyElement> = Vec::new();

        let matching_themes = self.render_theme_rows(
            |t| {
                t.name.to_ascii_lowercase().contains(needle)
                    || t.id.to_ascii_lowercase().contains(needle)
                    || "theme appearance color".contains(needle)
            },
            cx,
        );
        if !matching_themes.is_empty() {
            sections.push(
                settings_section("Themes", matching_themes, &self.tokens, &self.geometry)
                    .into_any_element(),
            );
        }

        let mut window_matches: Vec<AnyElement> = Vec::new();
        if "reduce transparency opaque frosted window appearance".contains(needle) {
            let entity = cx.entity();
            let reduce_switch = pill_switch(
                "conn-settings-search-reduce-transparency",
                self.reduce_transparency,
                &self.tokens,
                move |_window, cx| {
                    entity.update(cx, |this, cx| this.toggle_reduce_transparency(cx));
                },
            );
            window_matches.push(settings_row(
                "Reduce transparency",
                Some("Use opaque card surfaces instead of translucent frosted fills."),
                reduce_switch.into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }
        if "keep composer context visible branch worktree strip prompt appearance".contains(needle)
        {
            let entity = cx.entity();
            let context_switch = pill_switch(
                "conn-settings-search-persist-composer-context-strip",
                self.persist_composer_context_strip,
                &self.tokens,
                move |_window, cx| {
                    entity.update(cx, |this, cx| {
                        this.toggle_persist_composer_context_strip(cx)
                    });
                },
            );
            window_matches.push(settings_row(
                "Keep composer context visible",
                Some("Show the branch and worktree strip below the composer on active threads."),
                context_switch.into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }
        if !window_matches.is_empty() {
            sections.push(
                settings_section("Window", window_matches, &self.tokens, &self.geometry)
                    .into_any_element(),
            );
        }

        let matching_shortcuts: Vec<AnyElement> = KEYBOARD_SHORTCUTS
            .iter()
            .filter(|&&(title, desc, _)| {
                title.to_ascii_lowercase().contains(needle)
                    || desc.to_ascii_lowercase().contains(needle)
                    || "keyboard shortcut hotkey".contains(needle)
            })
            .map(|&(title, desc, keys)| {
                let mut caps = div().flex().flex_row().items_center().gap(px(4.0));
                for &key in keys {
                    caps = caps.child(kbd_cap(key, &self.tokens));
                }
                settings_row(
                    title,
                    Some(desc),
                    caps.into_any_element(),
                    &self.tokens,
                    &self.geometry,
                )
            })
            .collect();
        if !matching_shortcuts.is_empty() {
            sections.push(
                settings_section(
                    "Keyboard shortcuts",
                    matching_shortcuts,
                    &self.tokens,
                    &self.geometry,
                )
                .into_any_element(),
            );
        }

        if "connection server url websocket status transport orbit profile sync workspaces operator dictation voice token"
            .contains(needle)
        {
            sections.push(self.render_connections_page(cx));
        }

        if "scheduled tasks cron recurring interval webhook deliveries hmac automation"
            .contains(needle)
        {
            sections.push(self.scheduled_tasks.clone().into_any_element());
        }

        if "passwords password manager vault vaultwarden credentials logins sign in autofill connection status test logins test users seed accounts development one-time code agents protection hide passwords block agent scripts after a fill javascript evaluate redact protect leak fill on subdomains of a saved site origin domain host match dedicated conn account"
            .contains(needle)
        {
            sections.push(self.passwords.clone().into_any_element());
        }

        if "editor font family font size line height syntax theme jetbrains mono".contains(needle)
            || conn_panel_files::editor_settings::Palette::ALL
                .iter()
                .any(|palette| palette.label().to_lowercase().contains(needle))
        {
            sections.push(self.render_editor_page(cx));
        }

        if sections.is_empty() {
            return div()
                .py(px(24.0))
                .text_size(px(self.geometry.ui_font_size_px))
                .line_height(px(self.geometry.ui_line_height_px))
                .text_color(hsla(self.tokens.muted_foreground))
                .child("No settings match your search.")
                .into_any_element();
        }

        div()
            .flex()
            .flex_col()
            .w_full()
            .gap(px(20.0))
            .children(sections)
            .into_any_element()
    }

    /// The rows of one group: the themes that are `shown`.
    fn render_theme_rows(
        &self,
        shown: impl Fn(&ThemeOption) -> bool,
        cx: &mut Context<'_, Self>,
    ) -> Vec<AnyElement> {
        let themes: Vec<&ThemeOption> = self.themes.iter().filter(|t| shown(t)).collect();
        let count = themes.len();
        themes
            .into_iter()
            .enumerate()
            .map(|(index, theme)| {
                round_group_row(self.render_theme_row(theme, cx), index, count).into_any_element()
            })
            .collect()
    }

    fn render_theme_row(
        &self,
        theme: &ThemeOption,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + Styled + use<> {
        let fg = hsla(self.tokens.foreground);
        let muted_raised = hsla(self.tokens.muted_foreground_raised);
        let hover_bg = chrome::hover_fill(&self.tokens);
        let selected_bg = chrome::selected_fill(&self.tokens);
        let ring = hsla(self.tokens.ring);
        let border = chrome::bar_control_border(&self.tokens);

        let is_active = theme.id == self.active_theme_id;
        let theme_id = theme.id.clone();

        let swatch = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .p(px(4.0))
            .rounded(px(9999.0))
            .bg(hsla(theme.bg))
            .border_1()
            .border_color(if is_active { ring } else { border })
            .child(
                div()
                    .size(px(10.0))
                    .rounded(px(9999.0))
                    .bg(hsla(theme.sidebar)),
            )
            .child(
                div()
                    .size(px(10.0))
                    .rounded(px(9999.0))
                    .bg(hsla(theme.primary)),
            )
            .child(
                div()
                    .size(px(10.0))
                    .rounded(px(9999.0))
                    .bg(hsla(theme.accent)),
            );

        let mut row = div()
            .id(SharedString::from(format!("conn-theme-row-{}", theme.id)))
            .test_support()
            .a11y_button(
                SharedString::from(format!("settings.theme.{}", theme.id)),
                theme.name.clone(),
            )
            .aria_selected(is_active)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .cursor_pointer()
            .text_size(px(self.geometry.ui_font_size_px))
            .line_height(px(self.geometry.ui_line_height_px))
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                this.select_theme(theme_id.clone(), cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .min_w_0()
                    .child(swatch)
                    .child(
                        div()
                            .font_weight(if is_active {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(fg)
                            .child(theme.name.clone()),
                    ),
            )
            .child(if is_active {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .text_color(fg)
                    .child("Active")
                    .child(icons::chrome(IconName::Check, fg))
                    .into_any_element()
            } else {
                div()
                    .text_color(muted_raised)
                    .child(theme.id.clone())
                    .into_any_element()
            });

        if is_active {
            row = row.bg(selected_bg);
        } else {
            row = row.hover(move |s| s.bg(hover_bg));
        }

        row
    }

    fn render_connections_page(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let fg = hsla(self.tokens.foreground);
        let muted = hsla(self.tokens.muted_foreground_raised);
        let control_bg = hsla(self.tokens.shell_control_raised);
        let control_border = hsla(self.tokens.shell_control_raised_border);
        let hover_bg = hsla(self.tokens.sidebar_row_hover);
        let selected_bg = hsla(self.tokens.shell_highlight);

        let url_label = self
            .connection
            .server_url
            .clone()
            .unwrap_or_else(|| "Not connected (demo fixture)".to_owned());

        let (status_text, status_color) = match &self.connection.status {
            Some(ConnectionStatus::Connected) => {
                ("Connected".to_owned(), hsla(self.tokens.success))
            }
            Some(ConnectionStatus::Connecting) => {
                ("Connecting…".to_owned(), hsla(self.tokens.warning))
            }
            Some(ConnectionStatus::Reconnecting { attempt }) => (
                format!("Reconnecting (attempt {attempt})"),
                hsla(self.tokens.warning),
            ),
            Some(ConnectionStatus::Failed(err)) => {
                (format!("Failed: {err}"), hsla(self.tokens.destructive))
            }
            None => ("Offline".to_owned(), muted),
        };

        let status_pill = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .text_size(px(self.geometry.ui_font_size_px))
            .line_height(px(self.geometry.ui_line_height_px))
            .text_color(fg)
            .child(div().size(px(8.0)).rounded(px(9999.0)).bg(status_color))
            .child(status_text);

        let server_label = self
            .connection
            .server_label
            .clone()
            .unwrap_or_else(|| "Active server".to_owned());

        let rows = vec![
            settings_row_with_id(
                "connections-active-server",
                &server_label,
                Some(&url_label),
                status_pill.into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
            settings_row(
                "Transport",
                Some("Typed conn-ws / conn-contract RPC over WebSocket."),
                div()
                    .text_size(px(self.geometry.ui_font_size_px))
                    .line_height(px(self.geometry.ui_line_height_px))
                    .text_color(muted)
                    .child("WebSocket /ws")
                    .into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
        ];

        // Orbit Nodes section (`Settings › Connections › Orbit Nodes`).
        let mut node_rows: Vec<AnyElement> = Vec::new();
        let primary_agent_id =
            conn_desktop::orbit::select_primary_agent_node(&self.orbit.fleet.nodes, None)
                .map(|node| node.server_id.clone());
        for (idx, node) in self.orbit.fleet.nodes.iter().enumerate() {
            let sid = node.server_id.clone();
            let is_active = self.orbit.active_server_id.as_deref() == Some(sid.as_str());
            let is_connecting = self.orbit.connecting_server_id.as_deref() == Some(sid.as_str());
            let is_local = self
                .orbit
                .local_node_name
                .as_deref()
                .is_some_and(|local| node.label.eq_ignore_ascii_case(local));
            let is_paired = self.orbit.paired_server_ids.iter().any(|p| p == &sid);
            let title = if is_local {
                format!("{} (This Mac)", node.display_title())
            } else {
                node.display_title()
            };
            let mut subtitle = node.display_subtitle();
            if is_paired && !is_active {
                subtitle.push_str(" · paired");
            }
            let btn_label = if is_active {
                "Connected"
            } else if is_connecting {
                "Connecting…"
            } else {
                "Connect"
            };
            let btn_ax_id = SharedString::from(format!("settings.orbit.node.{idx}.{sid}"));
            let mut btn = div()
                .id(SharedString::from(format!("conn-orbit-node-{idx}-{sid}")))
                .a11y_button(btn_ax_id, format!("{btn_label} {}", node.display_title()))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(control_border)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .child(btn_label);
            if is_active {
                btn = btn.bg(selected_bg).text_color(hsla(self.tokens.success));
            } else if is_connecting {
                btn = btn.bg(control_bg).text_color(hsla(self.tokens.warning));
            } else {
                let target_id = sid.clone();
                btn = btn
                    .bg(control_bg)
                    .text_color(fg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |_this, _: &ClickEvent, _window, cx| {
                        cx.emit(SettingsEvent::OrbitConnectTarget(target_id.clone()));
                    }));
            }
            node_rows.push(orbit_node_row(
                &format!("orbit-node-{idx}-{sid}"),
                &title,
                orbit_node_role_badge(node, primary_agent_id.as_deref()),
                &subtitle,
                btn.into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }

        // Orbit Instances section (`Settings › Connections › Orbit Instances`).
        let running_count = self.orbit.fleet.running_instance_count();
        let stopped_count = self
            .orbit
            .fleet
            .instances
            .len()
            .saturating_sub(running_count);
        let mut instance_rows: Vec<AnyElement> = Vec::new();
        for (idx, inst) in self.orbit.fleet.instances.iter().enumerate() {
            let awake = inst.is_awake();
            if !awake && !self.show_stopped_instances {
                continue;
            }
            let sid = inst.server_id.clone();
            let inst_id = inst.instance_id();
            let is_active = self.orbit.active_server_id.as_deref() == Some(sid.as_str());
            let is_connecting = self.orbit.connecting_server_id.as_deref() == Some(sid.as_str());
            let is_waking = inst_id.is_some() && self.orbit.waking_instance_id == inst_id;
            let title = inst.display_title();
            let subtitle = inst.display_subtitle();

            let (btn_label, btn_color) = if is_active {
                ("Connected", hsla(self.tokens.success))
            } else if is_waking {
                ("Waking…", hsla(self.tokens.warning))
            } else if is_connecting {
                ("Connecting…", hsla(self.tokens.warning))
            } else if awake {
                ("Connect", fg)
            } else {
                ("Wake", muted)
            };

            let btn_ax_id = SharedString::from(format!("settings.orbit.instance.{idx}.{sid}"));
            let mut btn = div()
                .id(SharedString::from(format!("conn-orbit-inst-{idx}-{sid}")))
                .a11y_button(btn_ax_id, format!("{btn_label} {title}"))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(control_border)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(btn_color)
                .child(btn_label);

            if is_active {
                btn = btn.bg(selected_bg);
            } else if is_waking || is_connecting {
                btn = btn.bg(control_bg);
            } else if awake {
                let target_id = sid.clone();
                btn = btn
                    .bg(control_bg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |_this, _: &ClickEvent, _window, cx| {
                        cx.emit(SettingsEvent::OrbitConnectTarget(target_id.clone()));
                    }));
            } else if let Some(instance_id) = inst_id {
                let target_id = sid.clone();
                btn = btn
                    .bg(control_bg)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |_this, _: &ClickEvent, _window, cx| {
                        cx.emit(SettingsEvent::OrbitWakeInstance {
                            instance_id,
                            server_id: target_id.clone(),
                        });
                    }));
            }

            let is_linked = self.orbit.linked_instance_ids.contains(&sid);
            let link_entity = cx.entity();
            let link_sid = sid.clone();
            let link_switch = pill_switch(
                SharedString::from(format!("conn-settings-link-{idx}-{sid}")),
                is_linked,
                &self.tokens,
                move |_window, cx| {
                    link_entity.update(cx, |this, cx| {
                        let linked = !this.orbit.linked_instance_ids.contains(&link_sid);
                        if linked {
                            this.orbit.linked_instance_ids.push(link_sid.clone());
                        } else {
                            this.orbit.linked_instance_ids.retain(|id| id != &link_sid);
                        }
                        cx.emit(SettingsEvent::LinkInstance {
                            server_id: link_sid.clone(),
                            linked,
                        });
                        cx.notify();
                    });
                },
            );
            instance_rows.push(settings_row_with_id(
                &format!("orbit-instance-{idx}-{sid}"),
                &title,
                Some(&format!(
                    "{subtitle} · {}",
                    if is_linked { "linked" } else { "not linked" }
                )),
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(link_switch)
                    .child(btn)
                    .into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }

        if stopped_count > 0 {
            let toggle_label = if self.show_stopped_instances {
                format!("Hide stopped ({stopped_count})")
            } else {
                format!("Show stopped ({stopped_count})")
            };
            let toggle_btn = div()
                .id("conn-orbit-toggle-stopped-instances")
                .a11y_button(
                    "settings.orbit.toggle-stopped-instances",
                    toggle_label.clone(),
                )
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(7.0))
                .bg(control_bg)
                .border_1()
                .border_color(control_border)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.show_stopped_instances = !this.show_stopped_instances;
                    cx.notify();
                }))
                .child(toggle_label);
            let summary =
                format!("{running_count} running · {stopped_count} stopped Orbit instance(s)");
            instance_rows.push(settings_row(
                "Stopped instances",
                Some(&summary),
                toggle_btn.into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }

        // Orbit Profile Sync section (`Settings › Connections › Orbit profile sync`).
        let (orbit_status_text, orbit_status_color, orbit_desc) = match &self.orbit.status {
            OrbitSyncStatus::Idle => (
                "Ready".to_owned(),
                muted,
                "Syncs workspaces, themes, and desktop preferences through Orbit Hub.".to_owned(),
            ),
            OrbitSyncStatus::Syncing => (
                "Syncing…".to_owned(),
                hsla(self.tokens.warning),
                "Contacting https://hub.orbit/api/v1/conn…".to_owned(),
            ),
            OrbitSyncStatus::Synced {
                node_name,
                wireguard_ip,
                profile_name,
                profile_version,
                workspace_count,
                custom_theme_count,
            } => (
                format!("{profile_name} · v{profile_version}"),
                hsla(self.tokens.success),
                format!(
                    "Node {node_name} ({wireguard_ip}) · {workspace_count} workspace(s) · {custom_theme_count} custom theme(s)"
                ),
            ),
            OrbitSyncStatus::Unbound {
                node_name,
                wireguard_ip,
            } => (
                format!("No profile bound ({node_name})"),
                hsla(self.tokens.warning),
                format!("Signed in as {wireguard_ip}. Pick or create a profile below."),
            ),
            OrbitSyncStatus::Offline(reason) => {
                ("Hub unreachable".to_owned(), muted, reason.clone())
            }
            OrbitSyncStatus::Refused(reason) => (
                "Access refused".to_owned(),
                hsla(self.tokens.warning),
                format!(
                    "{} Conn shows what it last read and asks nothing more. Once that is fixed in Orbit, choose Sync now.",
                    match reason {
                        conn_desktop::orbit::TasksErrorReason::NotANode =>
                            "The Orbit Hub does not know this Mac as a node.",
                        _ => "The Orbit Hub refused this Mac: it needs access to the Hub.",
                    }
                ),
            ),
        };

        let sync_btn = div()
            .id("conn-settings-orbit-sync-now")
            .a11y_button(
                "settings.orbit.sync-now",
                "Sync Orbit profile and fleet now",
            )
            .test_support()
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(7.0))
            .bg(control_bg)
            .border_1()
            .border_color(control_border)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|_this, _: &ClickEvent, _window, cx| {
                cx.emit(SettingsEvent::OrbitSyncNow);
            }))
            .child("Sync now");

        let orbit_status_control = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .child(
                div()
                    .id("conn-settings-orbit-status")
                    .a11y_group("settings.orbit.status", orbit_status_text.clone())
                    .test_support()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(self.geometry.ui_font_size_px))
                    .line_height(px(self.geometry.ui_line_height_px))
                    .text_color(fg)
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded(px(9999.0))
                            .bg(orbit_status_color),
                    )
                    .child(orbit_status_text),
            )
            .child(sync_btn);

        let mut orbit_rows = vec![settings_row(
            "Orbit Hub",
            Some(&orbit_desc),
            orbit_status_control.into_any_element(),
            &self.tokens,
            &self.geometry,
        )];

        if !self.orbit.profiles.is_empty() {
            let mut pills = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0));
            for (idx, profile) in self.orbit.profiles.iter().enumerate() {
                let profile_id = profile.id;
                let active = self.orbit.active_profile_id == Some(profile_id);
                let mut pill = div()
                    .id(SharedString::from(format!(
                        "conn-orbit-profile-{idx}-{profile_id}"
                    )))
                    .a11y_button(
                        SharedString::from(format!("settings.orbit.profile.{idx}.{profile_id}")),
                        format!("Bind Orbit profile {}", profile.name),
                    )
                    .aria_selected(active)
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(control_border)
                    .text_size(px(12.0))
                    .font_weight(if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active { fg } else { muted })
                    .cursor_pointer()
                    .on_click(cx.listener(move |_this, _: &ClickEvent, _window, cx| {
                        cx.emit(SettingsEvent::OrbitBindProfile(profile_id));
                    }))
                    .child(profile.name.clone());
                pill = if active {
                    pill.bg(selected_bg)
                } else {
                    pill.bg(control_bg).hover(move |s| s.bg(hover_bg))
                };
                pills = pills.child(pill);
            }
            orbit_rows.push(settings_row(
                "Orbit profile",
                Some("Profile bound to this Orbit Node."),
                pills.into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }

        // Create new profile row.
        let create_btn = div()
            .id("conn-settings-orbit-create-profile")
            .a11y_button("settings.orbit.create-profile", "Create Orbit profile")
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(7.0))
            .bg(control_bg)
            .border_1()
            .border_color(control_border)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let name = this.new_profile_input.read(cx).value().trim().to_owned();
                if !name.is_empty() {
                    this.new_profile_input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    cx.emit(SettingsEvent::OrbitCreateProfile(name));
                }
            }))
            .child("Create");
        orbit_rows.push(settings_row(
            "New profile",
            Some("Creates a profile on Orbit Hub and binds this Node to it."),
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(176.0))
                        .child(Input::new(&self.new_profile_input)),
                )
                .child(create_btn)
                .into_any_element(),
            &self.tokens,
            &self.geometry,
        ));

        let ws_enabled = self.orbit.prefs.sync_workspaces;
        let ws_entity = cx.entity();
        orbit_rows.push(settings_row(
            "Sync workspaces",
            Some("Keep workspace rail tiles and project groupings synced via Orbit."),
            pill_switch(
                "conn-settings-orbit-sync-workspaces",
                ws_enabled,
                &self.tokens,
                move |_window, cx| {
                    ws_entity.update(cx, |this, cx| {
                        this.orbit.prefs.sync_workspaces = !this.orbit.prefs.sync_workspaces;
                        cx.emit(SettingsEvent::OrbitToggleSyncWorkspaces(
                            this.orbit.prefs.sync_workspaces,
                        ));
                        cx.notify();
                    });
                },
            )
            .into_any_element(),
            &self.tokens,
            &self.geometry,
        ));

        let app_enabled = self.orbit.prefs.sync_appearance;
        let app_entity = cx.entity();
        orbit_rows.push(settings_row(
            "Sync appearance & themes",
            Some("Share light/dark theme slots and custom theme palettes across devices."),
            pill_switch(
                "conn-settings-orbit-sync-appearance",
                app_enabled,
                &self.tokens,
                move |_window, cx| {
                    app_entity.update(cx, |this, cx| {
                        this.orbit.prefs.sync_appearance = !this.orbit.prefs.sync_appearance;
                        cx.emit(SettingsEvent::OrbitToggleSyncAppearance(
                            this.orbit.prefs.sync_appearance,
                        ));
                        cx.notify();
                    });
                },
            )
            .into_any_element(),
            &self.tokens,
            &self.geometry,
        ));

        let desktop_enabled = self.orbit.prefs.sync_desktop_settings;
        let desktop_entity = cx.entity();
        orbit_rows.push(settings_row(
            "Sync desktop settings",
            Some("Sync desktop appearance preferences such as glass opacity."),
            pill_switch(
                "conn-settings-orbit-sync-desktop",
                desktop_enabled,
                &self.tokens,
                move |_window, cx| {
                    desktop_entity.update(cx, |this, cx| {
                        this.orbit.prefs.sync_desktop_settings =
                            !this.orbit.prefs.sync_desktop_settings;
                        cx.emit(SettingsEvent::OrbitToggleSyncDesktopSettings(
                            this.orbit.prefs.sync_desktop_settings,
                        ));
                        cx.notify();
                    });
                },
            )
            .into_any_element(),
            &self.tokens,
            &self.geometry,
        ));

        // Resolve differences (Use this device / Use the profile) + attribution.
        let resolve_desc = if !self.orbit.section_changes.is_empty() {
            self.orbit.section_changes.join(" · ")
        } else {
            "Replace the profile with this device's settings, or pull the profile onto this device."
                .to_owned()
        };
        let push_btn = div()
            .id("conn-settings-orbit-use-device")
            .a11y_button("settings.orbit.use-device", "Use this device settings")
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(7.0))
            .bg(control_bg)
            .border_1()
            .border_color(control_border)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|_this, _: &ClickEvent, _window, cx| {
                cx.emit(SettingsEvent::OrbitForcePush);
            }))
            .child("Use this device");
        let pull_btn = div()
            .id("conn-settings-orbit-use-profile")
            .a11y_button("settings.orbit.use-profile", "Use profile settings")
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(7.0))
            .bg(control_bg)
            .border_1()
            .border_color(control_border)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|_this, _: &ClickEvent, _window, cx| {
                cx.emit(SettingsEvent::OrbitForcePull);
            }))
            .child("Use the profile");
        orbit_rows.push(settings_row(
            "Resolve differences",
            Some(&resolve_desc),
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(push_btn)
                .child(pull_btn)
                .into_any_element(),
            &self.tokens,
            &self.geometry,
        ));

        if self.orbit.has_backup {
            let restore_btn = div()
                .id("conn-settings-orbit-restore-backup")
                .a11y_button("settings.orbit.restore-backup", "Restore previous settings")
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(7.0))
                .bg(control_bg)
                .border_1()
                .border_color(control_border)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(|_this, _: &ClickEvent, _window, cx| {
                    cx.emit(SettingsEvent::OrbitRestoreBackup);
                }))
                .child("Restore");
            orbit_rows.push(settings_row(
                "Restore previous settings",
                Some("Undo the last profile pull and restore this device's saved backup."),
                restore_btn.into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }

        if let Some(notice) = &self.orbit.notice {
            orbit_rows.push(settings_row(
                "Status notice",
                Some(notice),
                div().into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }

        let operator_save_btn = div()
            .id("conn-settings-operator-save")
            .test_support()
            .a11y_button("settings.operator.save", "Save operator settings")
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(7.0))
            .bg(control_bg)
            .border_1()
            .border_color(control_border)
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                this.save_operator_config(cx);
            }))
            .child("Save");

        let operator_notice = self.operator_saved_notice.as_ref().map(|msg| {
            div()
                .text_size(px(12.0))
                .text_color(hsla(self.tokens.success))
                .child(msg.clone())
        });

        let operator_control = conn_desktop::operator::OperatorControlInfo::load_default();
        let (operator_status_text, operator_status_color) = match operator_control {
            Some(ref info) if info.enabled == Some(false) => (
                "Local API off in Operator".to_owned(),
                hsla(self.tokens.warning),
            ),
            Some(ref info) if info.token.is_some() => (
                "Auto-detected from Operator".to_owned(),
                hsla(self.tokens.success),
            ),
            _ => (
                "Not detected (enable Local API in Operator)".to_owned(),
                muted,
            ),
        };

        let operator_rows = vec![
            settings_row_with_id(
                "operator-status",
                "Status",
                Some("Automatically reads Operator's local control.json token on this Mac."),
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(self.geometry.ui_font_size_px))
                    .line_height(px(self.geometry.ui_line_height_px))
                    .text_color(fg)
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded(px(9999.0))
                            .bg(operator_status_color),
                    )
                    .child(operator_status_text)
                    .into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
            settings_row_with_id(
                "operator-local-api-url",
                "Local API URL",
                Some("Operator local HTTP endpoint on this Mac (default http://127.0.0.1:12321)."),
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w(px(220.0))
                            .child(Input::new(&self.operator_url_input)),
                    )
                    .children(operator_notice)
                    .child(operator_save_btn)
                    .into_any_element(),
                &self.tokens,
                &self.geometry,
            ),
        ];

        let mut page = div()
            .flex()
            .flex_col()
            .w_full()
            .gap(px(20.0))
            .child(settings_section(
                "Active server",
                rows,
                &self.tokens,
                &self.geometry,
            ));

        if !node_rows.is_empty() {
            page = page.child(settings_section(
                "Orbit Nodes",
                node_rows,
                &self.tokens,
                &self.geometry,
            ));
        }
        // Linked environments (Conn: Settings › Connections, saved backends with a switch).
        let mut linked_rows: Vec<AnyElement> = Vec::new();
        for (idx, environment) in self.orbit.linked_environments.iter().enumerate() {
            let state_text = match environment.state {
                crate::orbit_info::LinkedEnvironmentState::Connected => {
                    format!("Connected · {} threads", environment.thread_count)
                }
                crate::orbit_info::LinkedEnvironmentState::Connecting => "Connecting…".to_owned(),
                crate::orbit_info::LinkedEnvironmentState::Offline => format!(
                    "Offline or asleep · showing {} saved threads",
                    environment.thread_count
                ),
                crate::orbit_info::LinkedEnvironmentState::Off => {
                    "Switched off · its threads are not listed".to_owned()
                }
            };
            let entity = cx.entity();
            let switch = pill_switch(
                SharedString::from(format!("conn-settings-linked-env-{idx}-{}", environment.id)),
                environment.enabled,
                &self.tokens,
                move |_window, cx| {
                    entity.update(cx, |this, cx| {
                        let Some(row) = this.orbit.linked_environments.get_mut(idx) else {
                            return;
                        };
                        row.enabled = !row.enabled;
                        cx.emit(SettingsEvent::LinkedEnvironmentEnabled {
                            environment_id: row.id.clone(),
                            enabled: row.enabled,
                        });
                        cx.notify();
                    });
                },
            );
            linked_rows.push(settings_row_with_id(
                &format!("linked-env-{idx}-{}", environment.id),
                &environment.label,
                Some(&state_text),
                switch.into_any_element(),
                &self.tokens,
                &self.geometry,
            ));
        }
        if !linked_rows.is_empty() {
            page = page.child(settings_section(
                "Linked environments",
                linked_rows,
                &self.tokens,
                &self.geometry,
            ));
        }
        if !instance_rows.is_empty() {
            page = page.child(settings_section(
                "Orbit Instances",
                instance_rows,
                &self.tokens,
                &self.geometry,
            ));
        }

        page.child(settings_section(
            "Orbit profile sync",
            orbit_rows,
            &self.tokens,
            &self.geometry,
        ))
        .child(settings_section(
            "Operator dictation",
            operator_rows,
            &self.tokens,
            &self.geometry,
        ))
        .into_any_element()
    }

    fn render_keyboard_page(&self) -> AnyElement {
        let rows = KEYBOARD_SHORTCUTS
            .iter()
            .map(|&(title, desc, keys)| {
                let mut caps = div().flex().flex_row().items_center().gap(px(4.0));
                for &key in keys {
                    caps = caps.child(kbd_cap(key, &self.tokens));
                }
                settings_row(
                    title,
                    Some(desc),
                    caps.into_any_element(),
                    &self.tokens,
                    &self.geometry,
                )
            })
            .collect();

        settings_section("Keyboard shortcuts", rows, &self.tokens, &self.geometry)
            .into_any_element()
    }
}

const KEYBOARD_SHORTCUTS: &[(&str, &str, &[&str])] = &[
    (
        "Command palette",
        "Search threads, projects, themes, and shell actions.",
        &["⌘", "K"],
    ),
    (
        "New thread",
        "Start composing a new thread in the current project.",
        &["⌘", "N"],
    ),
    (
        "Open settings",
        "Open the Settings modal from anywhere in the window.",
        &["⌘", ","],
    ),
    (
        "Toggle sidebar",
        "Show or hide the workspace rail and thread sidebar.",
        &["⌘", "B"],
    ),
    (
        "Toggle right panel",
        "Show or hide the Files, Diff, Terminal, and Browser panel.",
        &["⌘", "⌥", "B"],
    ),
    (
        "Terminal copy / paste / select all",
        "Copy mouse-selected text, paste clipboard, or select all in Terminal.",
        &["⌘", "C / V / A"],
    ),
    (
        "Dismiss modal or palette",
        "Close the active overlay and return focus to the shell.",
        &["Esc"],
    ),
];

impl Render for SettingsModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let viewport_w = f32::from(viewport.width);
        let viewport_h = f32::from(viewport.height);

        let modal_w = MODAL_MAX_WIDTH_PX.min(viewport_w - 2.0 * MODAL_MARGIN_PX);
        let modal_h = MODAL_MAX_HEIGHT_PX.min(viewport_h - 2.0 * MODAL_MARGIN_PX);

        let body = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .gap(px(self.geometry.shell_inset_px))
            .px(px(self.geometry.shell_inset_px))
            .pb(px(self.geometry.shell_inset_px))
            .child(self.render_nav(window, cx))
            .child(self.render_content(cx));

        let modal = div()
            .id("conn-settings-modal")
            .test_support()
            .a11y(gpui_kit::Role::Dialog, "settings.modal", "Settings")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    if this.passwords.read(cx).has_open_dialog() {
                        this.passwords
                            .update(cx, |view, cx| view.close_dialog(window, cx));
                    } else {
                        this.close(cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .flex()
            .flex_col()
            .w(px(modal_w))
            .h(px(modal_h))
            .rounded(px(self.geometry.window_radius_px))
            .overflow_hidden()
            // GPUI cannot blur in-window content, so the frame is opaque: never the chat showing
            // through.
            .bg(hsla(chrome::outer_shell_solid_fill(&self.tokens)))
            .font_family(".SystemUIFont")
            .text_size(px(self.geometry.ui_font_size_px))
            .line_height(px(self.geometry.ui_line_height_px))
            .text_color(hsla(self.tokens.foreground))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.render_header(cx))
            .child(body);

        // The line stands outside of the frame, so the cards are as far from its edge as the
        // window's are. GPUI's blur radius is a sigma, half of the lab's `0 16px 48px #0005`.
        let framed = div()
            .flex_shrink_0()
            .rounded(px(self.geometry.window_radius_px + MODAL_LINE_PX))
            .border(px(MODAL_LINE_PX))
            .border_color(chrome::bar_control_border(&self.tokens))
            .shadow(vec![BoxShadow {
                color: gpui_kit::hsla(0.0, 0.0, 0.0, 1.0 / 3.0),
                offset: point(px(0.0), px(16.0)),
                blur_radius: px(24.0),
                spread_radius: px(0.0),
                inset: false,
            }])
            .child(modal);

        conn_ui::overlay::deferred(
            anchored().position(point(px(0.0), px(0.0))).child(
                div()
                    .id("conn-settings-backdrop")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(viewport.width)
                    .h(viewport.height)
                    .bg(scrim())
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _window, cx| this.close(cx)),
                    )
                    .child(framed),
            ),
        )
        .with_priority(chrome::MODAL_LAYER_PRIORITY)
    }
}

/// Renders an open [`SettingsModal`] entity as a deferred window overlay.
#[must_use]
pub fn render_overlay(modal: &Entity<SettingsModal>) -> AnyElement {
    modal.clone().into_any_element()
}

/// What dims the window behind Settings: the lab's half of a near black, in light and dark.
fn scrim() -> Hsla {
    hsla(Rgba::new(10.0 / 255.0, 12.0 / 255.0, 15.0 / 255.0, 0.5))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrbitNodeRoleBadge {
    PrimaryAgent,
    Agent,
}

impl OrbitNodeRoleBadge {
    const fn label(self) -> &'static str {
        match self {
            Self::PrimaryAgent => "Primary agent",
            Self::Agent => "Agent",
        }
    }
}

/// `Primary agent` on the fleet's agent entry (`select_primary_agent_node` without the local
/// fallback), `Agent` on the other Nodes with the `agent` role.
fn orbit_node_role_badge(
    node: &conn_desktop::orbit::OrbitServerTarget,
    primary_agent_id: Option<&str>,
) -> Option<OrbitNodeRoleBadge> {
    if primary_agent_id == Some(node.server_id.as_str()) {
        Some(OrbitNodeRoleBadge::PrimaryAgent)
    } else if node.has_agent_role() {
        Some(OrbitNodeRoleBadge::Agent)
    } else {
        None
    }
}

/// Renders an Orbit Node row inside `Settings › Connections`, placing a subtle Conn-styled
/// `Agent` / `Primary agent` pill badge next to the node label.
fn orbit_node_row(
    row_id: &str,
    title: &str,
    role_badge: Option<OrbitNodeRoleBadge>,
    description: &str,
    trailing: AnyElement,
    tokens: &Tokens,
    geometry: &ShellGeometry,
) -> AnyElement {
    let fg = hsla(tokens.foreground);
    let muted_raised = hsla(tokens.muted_foreground_raised);

    let mut title_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(geometry.ui_font_size_px))
                .line_height(px(geometry.ui_line_height_px))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(title.to_owned()),
        );

    if let Some(badge) = role_badge {
        let (badge_bg, badge_border, badge_fg) = match badge {
            OrbitNodeRoleBadge::PrimaryAgent => (
                hsla_alpha(tokens.info, 0.14),
                hsla_alpha(tokens.info, 0.30),
                hsla(tokens.info_foreground),
            ),
            OrbitNodeRoleBadge::Agent => (
                hsla(tokens.shell_control_raised),
                hsla(tokens.shell_control_raised_border),
                muted_raised,
            ),
        };
        title_row = title_row.child(
            div()
                .flex_shrink_0()
                .px(px(7.0))
                .py(px(1.0))
                .rounded(px(9999.0))
                .bg(badge_bg)
                .border_1()
                .border_color(badge_border)
                .text_size(px(11.0))
                .line_height(px(16.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(badge_fg)
                .child(badge.label()),
        );
    }

    let text_col = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(2.0))
        .child(title_row)
        .child(
            div()
                .text_size(px(geometry.ui_font_size_px))
                .line_height(px(geometry.ui_line_height_px))
                .text_color(muted_raised)
                .child(description.to_owned()),
        );

    div()
        .id(SharedString::from(format!("settings-row-{row_id}")))
        .a11y_group(
            SharedString::from(format!("settings.row.{row_id}")),
            title.to_owned(),
        )
        .flex()
        .flex_row()
        .items_start()
        .justify_between()
        .gap(px(16.0))
        .w_full()
        .px(px(14.0))
        .py(px(12.0))
        .child(text_col)
        .child(div().flex_shrink_0().child(trailing))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use conn_desktop::orbit::{
        OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus, select_primary_agent_node,
    };

    use super::{OrbitNodeRoleBadge, orbit_node_role_badge};

    /// Quads of the last frame with what the layout checks read: bounds, corner and line.
    fn painted(
        window: &gpui_kit::Window,
    ) -> Vec<(gpui_kit::Bounds<gpui_kit::Pixels>, gpui_kit::Quad)> {
        use gpui_kit::{Bounds, point, px};
        let scale = window.scale_factor();
        let at = |v: gpui_kit::ScaledPixels| px(v.as_f32() / scale);
        window
            .painted_quads()
            .into_iter()
            .map(|quad| {
                let bounds = Bounds::from_corners(
                    point(at(quad.bounds.left()), at(quad.bounds.top())),
                    point(at(quad.bounds.right()), at(quad.bounds.bottom())),
                );
                (bounds, quad)
            })
            .collect()
    }

    /// A row's shape with the half gap above and below it.
    fn grown(mut row: gpui_kit::Bounds<gpui_kit::Pixels>) -> gpui_kit::Bounds<gpui_kit::Pixels> {
        row.origin.y -= gpui_kit::px(1.0);
        row.size.height += gpui_kit::px(2.0);
        row
    }

    fn close(a: gpui_kit::Bounds<gpui_kit::Pixels>, b: gpui_kit::Bounds<gpui_kit::Pixels>) -> bool {
        [
            a.left() - b.left(),
            a.right() - b.right(),
            a.top() - b.top(),
            a.bottom() - b.bottom(),
        ]
        .iter()
        .all(|apart| f32::from(*apart).abs() <= 0.5)
    }

    fn node_target(name: &str, roles: &[&str], is_primary_agent: bool) -> OrbitServerTarget {
        OrbitServerTarget {
            server_id: format!("node-{name}"),
            label: name.to_owned(),
            url: "http://10.44.0.8:3773".to_owned(),
            server_version: Some("0.1.7".to_owned()),
            registered_by: Some(name.to_owned()),
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Node {
                node_name: name.to_owned(),
                roles: roles.iter().map(|r| (*r).to_owned()).collect(),
                is_primary_agent,
            },
        }
    }

    fn badges(nodes: &[OrbitServerTarget]) -> Vec<Option<OrbitNodeRoleBadge>> {
        let primary = select_primary_agent_node(nodes, None).map(|n| n.server_id.as_str());
        nodes
            .iter()
            .map(|node| orbit_node_role_badge(node, primary))
            .collect()
    }

    #[test]
    fn badges_follow_the_primary_agent_selection() {
        use OrbitNodeRoleBadge::{Agent, PrimaryAgent};

        let fleet = [
            node_target("beast", &["router", "agent"], false),
            node_target("mini", &["agent"], true),
            node_target("nick", &["router"], false),
        ];
        assert_eq!(badges(&fleet), [Some(Agent), Some(PrimaryAgent), None]);

        let one_agent = [
            node_target("beast", &["agent"], false),
            node_target("nick", &[], false),
        ];
        assert_eq!(badges(&one_agent), [Some(PrimaryAgent), None]);

        let two_agents = [
            node_target("beast", &["agent"], false),
            node_target("mini", &["agent"], false),
        ];
        assert_eq!(badges(&two_agents), [Some(Agent), Some(Agent)]);

        assert_eq!(PrimaryAgent.label(), "Primary agent");
        assert_eq!(Agent.label(), "Agent");
    }

    #[gpui_kit::test]
    fn connections_page_renders_overlapping_names_without_duplicate_a11y_ids(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use conn_desktop::orbit::{OrbitFleet, OrbitTargetKind, OrbitTargetStatus};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{
            AppContext as _, Bounds, Corners, Point, ScrollDelta, WindowBounds, WindowOptions,
            point, px, size,
        };

        use super::{ALL_PAGES, SettingsConnectionInfo, SettingsModal, SettingsPage};
        use crate::orbit_info::{LinkedEnvironmentInfo, LinkedEnvironmentState, OrbitSettingsInfo};
        use conn_ui::chrome;
        use conn_ui::theme::hsla;

        let tokens = conn_theme::Tokens::derive(
            &conn_theme::theme_by_id("dark-ocean").expect("dark-ocean built-in theme missing"),
        );

        let mut orbit = OrbitSettingsInfo {
            fleet: OrbitFleet {
                instance_environment_ids: None,
                registry_nodes: Vec::new(),
                inventory: Vec::new(),
                nodes: vec![
                    node_target("mini", &["agent"], true),
                    node_target("nick-vm", &[], false),
                ],
                instances: vec![conn_desktop::orbit::OrbitServerTarget {
                    server_id: "inst-mini".to_owned(),
                    label: "mini".to_owned(),
                    url: "http://10.44.0.9:3773".to_owned(),
                    server_version: Some("0.5.10".to_owned()),
                    registered_by: Some("mini".to_owned()),
                    status: OrbitTargetStatus::Registered,
                    cleanup_pending: false,
                    kind: OrbitTargetKind::Instance {
                        instance_id: 7,
                        instance_name: "mini".to_owned(),
                        project_id: None,
                        project_name: None,
                        project_slug: None,
                        node_name: Some("mini".to_owned()),
                        instance_url: None,
                        power_state: None,
                    },
                }],
                local_node_name: Some("nick".to_owned()),
            },
            active_server_id: Some("node-mini".to_owned()),
            linked_environments: vec![
                LinkedEnvironmentInfo {
                    id: "env-mini".to_owned(),
                    label: "mini".to_owned(),
                    enabled: true,
                    state: LinkedEnvironmentState::Connected,
                    thread_count: 4,
                },
                LinkedEnvironmentInfo {
                    id: "env-nick-vm".to_owned(),
                    label: "nick-vm".to_owned(),
                    enabled: true,
                    state: LinkedEnvironmentState::Offline,
                    thread_count: 1,
                },
            ],
            ..OrbitSettingsInfo::default()
        };
        orbit.linked_instance_ids.push("inst-mini".to_owned());
        // A long list, half of it with one name.
        for n in 0..24_i64 {
            let mut instance = orbit.fleet.instances[0].clone();
            instance.server_id = format!("inst-more-{n}");
            if n % 2 == 0 {
                instance.label = format!("instance-{n}");
            }
            if let OrbitTargetKind::Instance { instance_id, .. } = &mut instance.kind {
                *instance_id = 100 + n;
            }
            orbit.fleet.instances.push(instance);
        }

        let connection = SettingsConnectionInfo {
            server_label: Some("mini".to_owned()),
            server_url: Some("http://10.44.0.8:3773".to_owned()),
            status: Some(conn_client::ConnectionStatus::Connected),
        };

        let (window, modal) = cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(1200.0), px(840.0)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        let mut m = SettingsModal::new(
                            "dark-ocean",
                            tokens.clone(),
                            false,
                            false,
                            connection,
                            None,
                            Vec::new(),
                            (None, String::new()),
                            orbit,
                            &[],
                            window,
                            cx,
                        );
                        m.select_page(SettingsPage::Connections, cx);
                        m
                    })
                },
            )
            .expect("failed opening settings test window")
        });

        // Rendering Settings -> Connections with identical titles ("mini", "nick-vm") across
        // Active server, Orbit Nodes, Linked environments, and Orbit Instances must not panic
        // on duplicate AccessKit node IDs.
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .expect("Settings -> Connections render frame failed");

        // The modal's width, its height, and that of the pages: at most 208px or 34%.
        let sizes = [
            ((1200.0, 840.0), (1040.0, 720.0), 208.0),
            // The app's smallest window.
            ((760.0, 480.0), (712.0, 432.0), 208.0),
            ((500.0, 300.0), (452.0, 252.0), 0.34 * 444.0),
        ];
        for theme_id in ["dark-ocean", "conn-light"] {
            let tokens = conn_theme::Tokens::derive(
                &conn_theme::theme_by_id(theme_id).expect("a built-in theme"),
            );
            cx.update(|cx| modal.update(cx, |m, cx| m.set_tokens(theme_id, tokens.clone(), cx)));
            for ((vw, vh), (w, h), nav_w) in sizes {
                let at = format!("{theme_id} {vw}x{vh}");
                cx.simulate_window_resize(window, size(px(vw), px(vh)));
                cx.update_window(window, |_, win, cx| {
                    win.render_frame(cx);
                    let scale = win.scale_factor();
                    let corners = |r: f32| Corners::all(px(r)).scale(scale);
                    let frame = win.find("conn-settings-modal").bounds();
                    let want = Bounds::new(
                        point(px((vw - w) / 2.0), px((vh - h) / 2.0)),
                        size(px(w), px(h)),
                    );
                    assert!(close(frame, want), "{at}: {frame:?}");

                    let pages = win.find("conn-settings-nav-card").bounds();
                    let page = win.find("conn-settings-content").bounds();
                    let (top, bottom) = (frame.top() + px(44.0), frame.bottom() - px(4.0));
                    let left = frame.left() + px(4.0);
                    let want_pages =
                        Bounds::from_corners(point(left, top), point(left + px(nav_w), bottom));
                    let want_page = Bounds::from_corners(
                        point(left + px(nav_w + 4.0), top),
                        point(frame.right() - px(4.0), bottom),
                    );
                    assert!(close(pages, want_pages), "{at}: {pages:?}");
                    assert!(close(page, want_page), "{at}: {page:?}");

                    let quads = painted(win);
                    let around = |of: Bounds<gpui_kit::Pixels>| {
                        quads
                            .iter()
                            .filter(|(b, _)| close(*b, of))
                            .map(|(_, quad)| *quad)
                            .collect::<Vec<_>>()
                    };
                    for card in [pages, page] {
                        let [fill] = around(card)[..] else {
                            panic!("{at}: one quad for a card, not {:?}", around(card));
                        };
                        let surface = hsla(chrome::card_solid_fill(&tokens));
                        assert_eq!(fill.background, surface.into(), "{at}");
                        assert_eq!(fill.corner_radii, corners(14.0), "{at}");
                        assert_eq!(fill.border_widths.left.as_f32(), 0.0, "{at}");
                        assert_eq!(fill.border_widths.top.as_f32(), 0.0, "{at}");
                    }
                    let drawn_between = quads.iter().find(|(b, _)| {
                        b.left() < page.left() - px(0.5)
                            && b.right() > pages.right() + px(0.5)
                            && b.top() > top
                            && b.bottom() < bottom
                    });
                    assert!(drawn_between.is_none(), "{at}: {drawn_between:?}");
                    let [shell, ..] = around(frame)[..] else {
                        panic!("{at}: no frame");
                    };
                    let outer = hsla(chrome::outer_shell_solid_fill(&tokens));
                    assert_eq!(shell.background, outer.into(), "{at}");
                    assert_eq!(shell.corner_radii, corners(18.0), "{at}");

                    // The search and the rows under it.
                    let search = win.find("conn-settings-search").bounds();
                    let wide = pages.size.width - px(8.0);
                    let want_search =
                        Bounds::new(pages.origin + point(px(4.0), px(4.0)), size(wide, px(28.0)));
                    assert!(close(search, want_search), "{at}: {search:?}");
                    let row = |n: usize| {
                        Bounds::new(
                            point(search.left(), search.bottom() + px(8.0 + 30.0 * n as f32)),
                            size(wide, px(28.0)),
                        )
                    };
                    let chosen = ALL_PAGES
                        .iter()
                        .position(|p| *p == SettingsPage::Connections)
                        .expect("listed");
                    let fill_of = |win: &gpui_kit::Window, n: usize| {
                        painted(win)
                            .into_iter()
                            .find(|(b, quad)| {
                                close(*b, row(n)) && quad.corner_radii == corners(10.0)
                            })
                            .map(|(_, quad)| quad.background)
                    };
                    for n in 0..ALL_PAGES.len() {
                        // A row reacts in half of the gap on either side of it.
                        let hit = win.find(("conn-settings-nav", n)).bounds();
                        assert!(close(hit, grown(row(n))), "{at}: row {n} {hit:?}");
                    }
                    if vh > 300.0 {
                        win.hover(("conn-settings-nav", 1_usize), cx);
                        let selected = chrome::selected_fill(&tokens);
                        assert_eq!(fill_of(win, chosen), Some(selected.into()), "{at}");
                        let hovered = chrome::hover_fill(&tokens);
                        assert_eq!(fill_of(win, 1), Some(hovered.into()), "{at}");
                        assert_eq!(fill_of(win, 2), None, "{at}");
                    }

                    // Every group on the page.
                    let groups: Vec<_> = painted(win)
                        .into_iter()
                        .filter(|(_, quad)| quad.background == chrome::bar_fill(&tokens).into())
                        .filter(|(b, _)| b.left() == page.left() + px(28.0))
                        .collect();
                    assert!(!groups.is_empty(), "{at}: no groups");
                    for (bounds, quad) in groups {
                        assert_eq!(quad.corner_radii, corners(12.0), "{at}: {bounds:?}");
                        let column = page.size.width.min(px(720.0)) - px(56.0);
                        assert!((bounds.size.width - column).abs() < px(0.6), "{at}");
                    }

                    // Each card scrolls by itself, and the search stays.
                    let last_row = ("conn-settings-nav", ALL_PAGES.len() - 1);
                    let first_top = win.find(("conn-settings-nav", 0_usize)).bounds().top();
                    let far = ScrollDelta::Pixels(point(px(0.0), px(-90000.0)));
                    win.scroll("conn-settings-content", far, cx);
                    win.render_frame(cx);
                    assert_eq!(
                        win.find(("conn-settings-nav", 0_usize)).bounds().top(),
                        first_top,
                        "{at}: the pages stay"
                    );
                    let save = win.find("conn-settings-operator-save").bounds();
                    // Below the app's smallest window a control may be wider than its row.
                    if vw >= 760.0 {
                        let inside = save.top() > page.top()
                            && save.bottom() <= page.bottom() - px(32.0)
                            && save.left() > page.left()
                            && save.right() <= page.right() - px(28.0);
                        assert!(inside, "{at}: the last action {save:?} in {page:?}");
                    }
                    win.scroll("conn-settings-pages", far, cx);
                    win.render_frame(cx);
                    assert_eq!(
                        win.find("conn-settings-operator-save").bounds(),
                        save,
                        "{at}: the page stays"
                    );
                    let last = win.find(last_row).bounds();
                    assert!(last.bottom() <= pages.bottom(), "{at}: {last:?}");
                    assert_eq!(win.find("conn-settings-search").bounds(), search, "{at}");
                    let near = ScrollDelta::Pixels(point(px(0.0), px(90000.0)));
                    win.scroll("conn-settings-pages", near, cx);
                    win.scroll("conn-settings-content", near, cx);

                    // Nothing matches, then the clear button brings the page back.
                    assert!(win.try_find("conn-settings-search-clear").is_none(), "{at}");
                    win.click("conn-settings-search", cx);
                    win.input("zzzz", cx);
                    win.render_frame(cx);
                    assert!(
                        win.try_find("conn-settings-operator-save").is_none(),
                        "{at}"
                    );
                    assert_eq!(fill_of(win, chosen), None, "{at}: none is chosen");
                    let tab = win.find(("conn-settings-nav", chosen));
                    assert_eq!(tab.selected(), Some(false), "{at}");
                    win.click("conn-settings-search-clear", cx);
                    win.render_frame(cx);
                    assert!(win.try_find("conn-settings-search-clear").is_none(), "{at}");
                    let tab = win.find(("conn-settings-nav", chosen));
                    assert_eq!(tab.selected(), Some(true), "{at}");
                    win.input("q", cx);
                    win.render_frame(cx);
                    assert!(
                        win.try_find("conn-settings-search-clear").is_some(),
                        "{at}: the search keeps the keyboard"
                    );
                    win.click("conn-settings-search-clear", cx);
                    win.scroll("conn-settings-content", far, cx);
                    win.render_frame(cx);
                    assert_eq!(
                        win.find("conn-settings-operator-save").bounds(),
                        save,
                        "{at}"
                    );
                    win.scroll("conn-settings-content", near, cx);
                })
                .expect("the window is open");
            }
        }

        // Results of many pages at once have no duplicate IDs either, and a page's row leaves
        // them. The first and last theme's fill follows the group's corners.
        cx.simulate_window_resize(window, size(px(1200.0), px(840.0)));
        cx.update_window(window, |_, win, cx| {
            for needle in ["o", "s", "t", "status", "connection", "theme", "window"] {
                win.click("conn-settings-search", cx);
                win.input(needle, cx);
                win.render_frame(cx);
                win.click("conn-settings-search-clear", cx);
            }
            win.click("conn-settings-search", cx);
            win.input("theme", cx);
            let themes = conn_theme::builtin_themes();
            let first = format!("conn-theme-row-{}", themes[0].id);
            win.hover(gpui_kit::SharedString::from(first.clone()), cx);
            let row = win.find(gpui_kit::SharedString::from(first)).bounds();
            let (_, fill) = painted(win)
                .into_iter()
                .find(|(b, _)| close(*b, row))
                .expect("a hovered theme has a fill");
            let radius = px(11.0).scale(win.scale_factor());
            assert_eq!(fill.corner_radii.top_left, radius);
            assert_eq!(fill.corner_radii.top_right, radius);
            assert_eq!(fill.corner_radii.bottom_left.as_f32(), 0.0);

            win.click(("conn-settings-nav", 0_usize), cx);
            win.render_frame(cx);
            assert!(win.try_find("conn-settings-search-clear").is_none());
            assert!(
                win.try_find("conn-settings-auto-reload-when-idle")
                    .is_some()
            );
        })
        .expect("the window is open");
    }

    #[gpui_kit::test]
    fn the_idle_auto_reload_switch_is_off_by_default_and_emits_its_choice(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};

        use super::{SettingsConnectionInfo, SettingsEvent, SettingsModal, SettingsPage};

        let tokens = conn_theme::Tokens::derive(
            &conn_theme::theme_by_id("dark-ocean").expect("dark-ocean built-in theme missing"),
        );
        let (window, modal) = cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(1200.0), px(840.0)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        let mut m = SettingsModal::new(
                            "dark-ocean",
                            tokens.clone(),
                            false,
                            false,
                            SettingsConnectionInfo::default(),
                            None,
                            Vec::new(),
                            (None, String::new()),
                            crate::orbit_info::OrbitSettingsInfo::default(),
                            &[],
                            window,
                            cx,
                        );
                        m.select_page(SettingsPage::General, cx);
                        m
                    })
                },
            )
            .expect("failed opening settings test window")
        });
        let events: Rc<RefCell<Vec<SettingsEvent>>> = Rc::default();
        let seen = Rc::clone(&events);
        let _sub = cx.update(|cx| {
            cx.subscribe(&modal, move |_, event: &SettingsEvent, _| {
                seen.borrow_mut().push(event.clone());
            })
        });
        assert!(
            !cx.read(|cx| modal.read(cx).auto_reload_when_idle()),
            "off by default"
        );
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .expect("render");
        let shown = cx
            .update_window(window, |_, w, _| {
                w.elements()
                    .iter()
                    .any(|e| e.label() == Some("Auto reload when idle"))
            })
            .expect("window");
        assert!(shown, "General shows the switch");

        cx.update(|cx| modal.update(cx, |m, cx| m.toggle_auto_reload_when_idle(cx)));
        cx.update(|cx| modal.update(cx, |m, cx| m.toggle_auto_reload_when_idle(cx)));
        assert_eq!(
            *events.borrow(),
            vec![
                SettingsEvent::AutoReloadWhenIdle(true),
                SettingsEvent::AutoReloadWhenIdle(false)
            ]
        );
        // The saved choice shows without emitting anything.
        cx.update(|cx| modal.update(cx, |m, cx| m.set_auto_reload_when_idle(true, cx)));
        assert!(cx.read(|cx| modal.read(cx).auto_reload_when_idle()));
        assert_eq!(events.borrow().len(), 2);

        // One press is one choice. A filter, its clear button and another page tell nothing and
        // keep it.
        let switch = "conn-settings-auto-reload-when-idle";
        cx.update_window(window, |_, w, cx| {
            w.click(switch, cx);
            assert_eq!(w.find(switch).checked(), Some(false));
            w.click("conn-settings-search", cx);
            w.input("zzzz", cx);
            w.render_frame(cx);
            assert!(w.try_find(switch).is_none(), "filtered out");
            w.click("conn-settings-search-clear", cx);
            assert_eq!(w.find(switch).checked(), Some(false));
            w.click(("conn-settings-nav", 8_usize), cx);
            assert!(w.try_find(switch).is_none(), "another page");
            w.click(("conn-settings-nav", 0_usize), cx);
            assert_eq!(w.find(switch).checked(), Some(false));
        })
        .expect("window");
        assert_eq!(
            events.borrow()[2..],
            [SettingsEvent::AutoReloadWhenIdle(false)]
        );
    }
}
