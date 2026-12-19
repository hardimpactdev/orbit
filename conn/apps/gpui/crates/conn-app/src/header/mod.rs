//! 44px transparent glass chat header (`ChatHeader.tsx`, `WorkspaceBreadcrumb.tsx`,
//! and `PanelLayoutControls.tsx` parity).
//!
//! Geometry (`apps/web/src/components/ChatView.tsx`, `chat/ChatHeader.tsx`,
//! `chat/PanelLayoutControls.tsx`, `WorkspaceBreadcrumb.tsx`):
//! - Header height: `44px` (`--shell-header-height`), transparent over frosted frame.
//! - Left padding: `20px` (`sm:px-5`) when the sidebar is open; `90px`
//!   (`--desktop-window-controls-inset`) when collapsed so the `28px` sidebar
//!   reopen button stays at `x = 90px` right of the macOS traffic lights.
//! - Right padding: `11px` (`--workspace-controls-right`).
//! - Breadcrumb: `14px` (`text-sm`), `12px` (`sm:gap-3`) between segments:
//!   `14px` (`size-3.5`) project favicon + `6px` (`gap-1.5`) + muted project label,
//!   `/` in muted icon tone, and medium foreground thread title.
//! - Right controls (`ThreadPanelHeaderControl` / `PanelLayoutControls`):
//!   - When the right panel is open, Conn shows only the `28px` ghost thread-details
//!     button (`SquareMenu` -> `superhero/panel-menu.svg`, `16px`), which opens the
//!     `ThreadDetailsCard` popover (`details_card.rs`).
//!   - When the right panel is closed, Conn shows the `gap-1` (`4px`) ghost toggle
//!     trio: thread details (`panel-menu`), terminal drawer (`panel-bottom`), and
//!     right panel (`sidebar-right`).
//! - The project chip starts a new thread in that project; the thread title opens the
//!   Thread Actions menu (hover chevron, click after `500ms`), double-click renames inline,
//!   and right-click anywhere on the header opens the same menu.

pub(crate) mod details_card;

use gpui_kit::TestSupportExt as _;

use conn_state::{LayoutState, ShellState};
use conn_theme::{ShellGeometry, Tokens};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    Context, Entity, InteractiveElement as _, MouseButton, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, WindowControlArea, div, px,
};

use crate::a11y::ConnA11yExt as _;
use crate::app::ConnApp;
use crate::icons;
use crate::panels::chrome::ConnTooltipExt as _;
use crate::shell::MACOS_TRAFFIC_LIGHTS_INSET_PX;
use crate::sidebar::ThreadProject;
use crate::theme::{hsla, hsla_alpha};

/// `sm:h-7 sm:min-w-7` (`28px`) for `Toggle size="sm"` and `SidebarTrigger`.
const HEADER_CONTROL_BTN_PX: f32 = 28.0;
/// `sm:px-5` (`20px`) left padding on desktop when the sidebar is open.
const HEADER_LEFT_PAD_OPEN_PX: f32 = 20.0;
/// `text-sm` (`14px`) breadcrumb font size (`WorkspaceBreadcrumb.tsx`).
const BREADCRUMB_FONT_SIZE_PX: f32 = 14.0;
/// `size-3.5` (`14px`) project favicon inside the breadcrumb (`ChatHeader.tsx:296`).
const BREADCRUMB_FAVICON_PX: f32 = 14.0;
/// `--control-radius: 0.5rem` (`8px`) on `SidebarTrigger`.
const SIDEBAR_TOGGLE_RADIUS_PX: f32 = 8.0;

/// Header state the chat header reads from `ConnApp`.
pub(crate) struct ChatHeaderProps<'a> {
    pub(crate) shell: &'a ShellState,
    pub(crate) layout: &'a LayoutState,
    pub(crate) timeline: Option<&'a conn_state::ThreadState>,
    pub(crate) draft_project_id: Option<&'a str>,
    /// Whether the Thread Details card is open (`SquareMenu` pressed).
    pub(crate) details_open: bool,
    /// Whether the terminal drawer under the chat is open (`PanelBottom` pressed).
    pub(crate) terminal_open: bool,
    /// The header title is being renamed inline with this input.
    pub(crate) header_rename: Option<&'a Entity<InputState>>,
    /// Verified on-disk bundle update waiting for the user to restart.
    pub(crate) available_update: Option<&'a crate::update_check::AvailableUpdate>,
    /// Where a click on the update pill stands (waiting for an agent, updating, failed).
    pub(crate) update_state: crate::app::HandoverUiState,
    pub(crate) tokens: &'a Tokens,
    pub(crate) geometry: &'a ShellGeometry,
}

/// The project identity the header shows for `thread`, the same [`ThreadProject`] its sidebar
/// row shows, and the Conn project a click opens a draft in. The draft target is the thread's
/// own Conn project whatever identity is shown, so a Hub filing never changes where a new
/// thread starts.
#[must_use]
pub(crate) fn header_project<'a>(
    shell: &'a ShellState,
    thread: Option<conn_state::thread_details::ThreadRecord<'a>>,
) -> (ThreadProject<'a>, Option<&'a str>) {
    let Some(thread) = thread else {
        return (ThreadProject::None, None);
    };
    let conn_project = shell.project_for_thread(thread.id(), thread.project_id());
    let shown = match thread {
        conn_state::thread_details::ThreadRecord::Listed(row) => {
            ThreadProject::of(shell, row, conn_project)
        }
        conn_state::thread_details::ThreadRecord::Open(_) => {
            conn_project.map_or(ThreadProject::None, ThreadProject::Conn)
        }
    };
    (shown, conn_project.map(|p| p.id.as_str()))
}

/// Renders the 44px transparent chat header matching real Conn.
#[must_use]
pub(crate) fn render_chat_header(
    props: &ChatHeaderProps<'_>,
    cx: &mut Context<'_, ConnApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    #[cfg(test)]
    crate::render_stats::rendered(|c| &mut c.header);
    let (shell, layout, draft_project_id, tokens, geometry) = (
        props.shell,
        props.layout,
        props.draft_project_id,
        props.tokens,
        props.geometry,
    );
    let fg = hsla(tokens.foreground);
    let muted = hsla(tokens.muted_foreground);
    let separator_color = hsla_alpha(tokens.muted_foreground, 0.55);
    let sidebar_hover_bg = hsla(tokens.sidebar_row_hover);

    let active_thread = layout.selected_thread_id.as_deref().and_then(|id| {
        conn_state::thread_details::ThreadRecord::resolve(shell, props.timeline, id)
    });
    let (header_project, draft_target) = header_project(shell, active_thread);

    let thread_title = if draft_project_id.is_some() {
        "New thread"
    } else {
        active_thread
            .map(conn_state::thread_details::ThreadRecord::title)
            .unwrap_or("New thread")
    };

    // When the sidebar is collapsed, clear the macOS traffic lights (`90px`)
    // so the reopen-sidebar toggle sits at the exact same x=90px coordinate.
    let left_pad = if layout.sidebar_open {
        px(HEADER_LEFT_PAD_OPEN_PX)
    } else {
        px(MACOS_TRAFFIC_LIGHTS_INSET_PX)
    };

    let mut left_group = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .flex_1()
        .min_w_0()
        .overflow_hidden();

    if !layout.sidebar_open {
        left_group = left_group.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .flex_shrink_0()
                .child(
                    div()
                        .id("header-open-sidebar")
                        .test_support()
                        .a11y_button("header.open-sidebar", "Show sidebar")
                        .aria_keyshortcuts("Meta+B")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(HEADER_CONTROL_BTN_PX))
                        .flex_shrink_0()
                        .rounded(px(SIDEBAR_TOGGLE_RADIUS_PX))
                        .cursor_pointer()
                        .hover(move |s| s.bg(sidebar_hover_bg))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|app, _event, _window, cx| {
                            app.toggle_sidebar(cx);
                        }))
                        .conn_tooltip("Show sidebar (⌘B)", tokens)
                        .child(icons::chrome(IconName::PanelLeft, muted)),
                )
                .child(
                    div()
                        .id("header-open-settings")
                        .test_support()
                        .a11y_button("header.settings", "Open settings")
                        .aria_keyshortcuts("Meta+,")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(HEADER_CONTROL_BTN_PX))
                        .flex_shrink_0()
                        .rounded(px(SIDEBAR_TOGGLE_RADIUS_PX))
                        .cursor_pointer()
                        .hover(move |s| s.bg(sidebar_hover_bg))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|app, _event, window, cx| {
                            app.dismiss_thread_hover(cx);
                            app.open_settings(window, cx);
                        }))
                        .conn_tooltip("Settings (⌘,)", tokens)
                        .child(icons::chrome(IconName::Settings, muted)),
                ),
        );
    }

    // 14px breadcrumb (`ChatHeader.tsx` + `WorkspaceBreadcrumb.tsx`, `sm:gap-3` = 12px):
    // [14px project favicon + 6px gap + muted project label] / [medium foreground thread title].
    let mut breadcrumb = div()
        .id("header-breadcrumb")
        .a11y_group("header.breadcrumb", "Thread breadcrumb")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .min_w_0()
        .flex_1()
        .overflow_hidden()
        .text_size(px(BREADCRUMB_FONT_SIZE_PX));

    // The project identity is the sidebar row's ([`ThreadProject`]): the Hub's Orbit Project
    // wherever it files the thread. A click opens a draft in the Conn project the thread lives
    // in, whatever identity is shown.
    if let Some(label) = header_project.label() {
        let label = label.to_owned();
        let mut chip = div()
            .id("header-project-chip")
            .test_support()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .flex_shrink_0()
            .max_w(px(160.0))
            .overflow_hidden()
            .rounded(px(4.0))
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(muted);
        if let Some(project_id) = draft_target {
            let project_id = project_id.to_owned();
            chip = chip
                .a11y_button("header.project", format!("New thread in {label}"))
                .cursor_pointer()
                .hover(move |s| s.text_color(fg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |app, _, window, cx| {
                    app.open_project_draft(project_id.clone(), Some(window), cx);
                }))
                .conn_tooltip(format!("New thread in {label}"), tokens);
        } else {
            chip = chip.a11y_group("header.project", label.clone());
        }
        breadcrumb = breadcrumb
            .child(
                chip.child(header_project.favicon(BREADCRUMB_FAVICON_PX, tokens))
                    .child(div().min_w_0().truncate().child(label)),
            )
            .child(div().flex_shrink_0().text_color(separator_color).child("/"));
    }

    let server_thread = draft_project_id.is_none() && active_thread.is_some();
    let parent = active_thread.filter(|_| server_thread).and_then(|thread| {
        let loaded = shell
            .agent_parent_id(thread)
            .and_then(|id| shell.find_thread(id));
        if let Some(from) = thread.delegating_parent() {
            Some((
                loaded.map_or(from.title.as_str(), |p| p.title.as_str()),
                from.thread_id.clone(),
                Some(from.environment_id.clone()),
            ))
        } else {
            loaded.map(|p| (p.title.as_str(), p.id.clone(), None))
        }
    });
    if let Some((title, id, environment)) = parent {
        breadcrumb = breadcrumb
            .child(
                div()
                    .id("parent-thread-crumb")
                    .test_support()
                    .a11y_button(
                        "header.parent-thread",
                        format!("Open parent thread: {title}"),
                    )
                    .flex_shrink(100.0)
                    .min_w(px(48.0))
                    .truncate()
                    .text_color(muted)
                    .cursor_pointer()
                    .hover(move |s| s.text_color(fg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |app, _, _, cx| {
                        if let Some(environment) = &environment {
                            app.open_remote_child(environment, &id, cx);
                        } else {
                            app.select_thread(id.clone(), cx);
                        }
                    }))
                    .conn_tooltip(title.to_owned(), tokens)
                    .child(title.to_owned()),
            )
            .child(div().flex_none().text_color(separator_color).child("/"));
    }
    if let Some(rename_input) = props.header_rename.filter(|_| server_thread) {
        // Inline header rename: `ring-1 ring-inset ring-ring/50`, commits on Enter and blur.
        breadcrumb = breadcrumb.child(
            div()
                .id("header-thread-rename")
                .a11y_group("header.thread-title.rename", "Rename thread")
                .flex_1()
                .min_w_0()
                .px(px(4.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(hsla_alpha(tokens.ring, 0.50))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_key_down(cx.listener(|app, event: &gpui_kit::KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        app.cancel_thread_rename(cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    Input::new(rename_input)
                        .appearance(false)
                        .text_size(px(BREADCRUMB_FONT_SIZE_PX)),
                ),
        );
    } else if let Some(thread) = active_thread.filter(|t| {
        server_thread && matches!(t, conn_state::thread_details::ThreadRecord::Listed(_))
    }) {
        // Thread title button: hover chevron, click opens the Thread Actions menu after the
        // `500ms` double-click window, double-click renames.
        let menu_id = thread.id().to_owned();
        let rename_id = thread.id().to_owned();
        let rename_title = thread.title().to_owned();
        let chevron_id = thread.id().to_owned();
        breadcrumb = breadcrumb.child(
            div()
                .id("header-thread-title")
                .a11y_button(
                    "header.thread-title",
                    format!("Thread actions for {thread_title}"),
                )
                .group("header-thread-title")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .min_w_0()
                .max_w_full()
                .rounded(px(4.0))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(
                    cx.listener(move |app, event: &gpui_kit::ClickEvent, window, cx| {
                        if event.click_count() >= 2 {
                            app.start_header_rename(
                                rename_id.clone(),
                                rename_title.clone(),
                                window,
                                cx,
                            );
                        } else {
                            app.schedule_header_title_menu(menu_id.clone(), event.position(), cx);
                        }
                    }),
                )
                .conn_tooltip(thread_title.to_owned(), tokens)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(thread_title.to_owned()),
                )
                .child(
                    div()
                        .id("header-thread-title-chevron")
                        .a11y_button("header.thread-title.menu", "Open thread actions menu")
                        .flex_shrink_0()
                        .opacity(0.0)
                        .group_hover("header-thread-title", |s| s.opacity(1.0))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(
                            cx.listener(move |app, event: &gpui_kit::ClickEvent, _, cx| {
                                cx.stop_propagation();
                                app.open_thread_menu(chevron_id.clone(), event.position(), cx);
                            }),
                        )
                        .child(icons::concept("superhero/chevron-down.svg", 14.0, muted)),
                ),
        );
    } else {
        breadcrumb = breadcrumb.child(
            div()
                .id("header-thread-title")
                .a11y(
                    gpui_kit::Role::Heading,
                    "header.thread-title",
                    thread_title.to_owned(),
                )
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .truncate()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(fg)
                .conn_tooltip(thread_title.to_owned(), tokens)
                .child(thread_title.to_owned()),
        );
    }

    left_group = left_group.child(breadcrumb);

    // Right-side controls (`ThreadPanelHeaderControl` / `PanelLayoutControls`):
    // When the right panel is open, only the thread details/linked items button sits on
    // the chat header; when closed, the terminal and right-panel toggles join it.
    // A subtle "Update ready" pill joins on the left of these controls only when an
    // on-disk bundle swap has been verified.
    let details_active = props.details_open;
    let mut right_group = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .flex_shrink_0();

    if let Some(update) = props.available_update {
        right_group = right_group.child(header_update_ready_pill(
            update,
            props.update_state,
            tokens,
            cx,
        ));
    }

    right_group = right_group.child(
        header_ghost_toggle(
            "header-thread-details",
            icons::PANEL_MENU,
            details_active,
            tokens,
            cx.listener(|app, _event, window, cx| {
                app.toggle_thread_details(window, cx);
            }),
        )
        .test_support()
        .a11y_button("header.thread-details", "Toggle thread details panel")
        .aria_selected(details_active)
        .conn_tooltip("Toggle thread details", tokens),
    );

    if !layout.right_panel_open {
        right_group = right_group
            .child(
                header_ghost_toggle(
                    "header-toggle-terminal",
                    icons::PANEL_BOTTOM,
                    props.terminal_open,
                    tokens,
                    cx.listener(|app, _event, window, cx| {
                        app.toggle_terminal_drawer(window, cx);
                    }),
                )
                .a11y_button("header.toggle-terminal", "Toggle terminal")
                .aria_selected(props.terminal_open)
                .aria_keyshortcuts("Meta+J")
                .conn_tooltip("Toggle terminal (⌘J)", tokens),
            )
            .child(
                header_ghost_toggle(
                    "header-toggle-right-panel",
                    icons::SIDEBAR_RIGHT,
                    false,
                    tokens,
                    cx.listener(|app, _event, _window, cx| {
                        app.toggle_right_panel(cx);
                    }),
                )
                .a11y_button("header.toggle-right-panel", "Toggle right panel")
                .aria_keyshortcuts("Meta+Alt+B")
                .conn_tooltip("Toggle right panel (⌘⌥B)", tokens),
            );
    }

    let menu_thread = active_thread
        .filter(|_| draft_project_id.is_none())
        .map(|t| t.id().to_owned());
    div()
        .id("chat-header-bar")
        .a11y(gpui_kit::Role::Toolbar, "header.bar", "Thread header")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .w_full()
        .h(px(geometry.header_height_px))
        .flex_shrink_0()
        .pl(left_pad)
        .pr(px(geometry.workspace_controls_right_px))
        .window_control_area(WindowControlArea::Drag)
        .on_mouse_down(MouseButton::Left, |event, window, _| {
            if event.click_count == 2 {
                window.zoom_window();
            } else {
                window.start_window_move();
            }
        })
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |app, event: &gpui_kit::MouseDownEvent, _, cx| {
                if let Some(thread_id) = &menu_thread {
                    cx.stop_propagation();
                    app.open_thread_menu(thread_id.clone(), event.position, cx);
                }
            }),
        )
        .child(left_group)
        .child(right_group)
}

/// Renders a `28px` ghost toggle button inside the `44px` chat header using the unified
/// `8px` shell-header corner radius (`SIDEBAR_TOGGLE_RADIUS_PX`), transparent rest,
/// `shell_highlight` hover, and icon at `foreground @ 80%`.
fn header_ghost_toggle(
    id: impl Into<gpui_kit::ElementId>,
    icon_path: &'static str,
    pressed: bool,
    tokens: &Tokens,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover_bg = hsla(tokens.shell_highlight);
    let icon_color = if pressed {
        hsla(tokens.foreground)
    } else {
        hsla_alpha(tokens.foreground, 0.80)
    };

    let mut btn = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(HEADER_CONTROL_BTN_PX))
        .flex_shrink_0()
        .rounded(px(SIDEBAR_TOGGLE_RADIUS_PX))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(icons::concept(icon_path, icons::CHROME_ICON_PX, icon_color));

    if pressed {
        btn = btn.bg(hover_bg);
    }

    btn
}

/// Renders the subtle "Update" capsule inside the `44px` chat header with fully rounded sides
/// and semantic `info` tokens. A turning arc stands in for the label while the new version
/// opens, so the pill is a plain 28px circle then.
fn header_update_ready_pill(
    update: &crate::update_check::AvailableUpdate,
    state: crate::app::HandoverUiState,
    tokens: &Tokens,
    cx: &mut Context<'_, ConnApp>,
) -> impl gpui_kit::IntoElement {
    use crate::app::HandoverUiState;
    // `(label, spinner, ax_label, tooltip)`: the spinner replaces the old static refresh icon,
    // and while only the spinner shows the pill collapses to a 28x28 circle.
    let (label, spinner, ax_label, tooltip) = match state {
        HandoverUiState::Idle => (
            Some("Update"),
            false,
            "Update ready, restart to apply",
            update.tooltip_label(),
        ),
        HandoverUiState::WaitingForAgent => (
            Some("Waiting…"),
            true,
            "Waiting for an agent before updating, click again to update now",
            "Click again to update now".to_owned(),
        ),
        HandoverUiState::Preparing => (
            None,
            true,
            "Updating",
            "Opening the new version…".to_owned(),
        ),
        HandoverUiState::Failed => (
            Some("Retry update"),
            false,
            "Update failed, click to retry",
            "The new version did not start. Click to try again".to_owned(),
        ),
    };
    let pill_bg = hsla_alpha(tokens.info, 0.12);
    let pill_hover_bg = hsla_alpha(tokens.info, 0.18);
    let pill_border = hsla_alpha(tokens.info, 0.24);
    let pill_hover_border = hsla_alpha(tokens.info, 0.36);
    let icon_color = hsla(tokens.info);
    let text_color = hsla(tokens.foreground);

    let spinner_only = spinner && label.is_none();

    let mut pill = div()
        .id("header-update-ready")
        .test_support()
        .a11y_button("header.update-ready", ax_label)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(px(HEADER_CONTROL_BTN_PX))
        .mr(px(2.0))
        .flex_shrink_0()
        .rounded_full()
        .bg(pill_bg)
        .border_1()
        .border_color(pill_border)
        .text_size(px(12.0))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(text_color)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(pill_hover_bg).border_color(pill_hover_border))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|app, _event, window, cx| {
            app.click_update(window, cx);
        }))
        .conn_tooltip(tooltip, tokens);

    pill = if spinner_only {
        pill.w(px(HEADER_CONTROL_BTN_PX)).px(px(0.0))
    } else {
        pill.px(px(11.0))
    };
    if spinner {
        pill = pill.child(crate::chat::spinner::TurningArc::new(13.0, icon_color));
    }
    if let Some(label) = label {
        pill = pill.child(label);
    }
    pill
}
