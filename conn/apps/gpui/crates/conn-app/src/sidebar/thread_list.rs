//! Thread sidebar column (`Sidebar.tsx`, `SidebarThreadHeader.tsx`, `SidebarThreadRow.tsx` parity).
//!
//! Layout matching real Conn (`apps/web/src/components/sidebar/`):
//! - `44px` transparent header with the sidebar toggle at `x = 90px` from the
//!   window edge (`36px` inside the sidebar column, right of macOS traffic lights).
//! - Inset panel card:
//!   - A bar without a line (`chrome::bar_row`) that stays while the list scrolls under it: the
//!     `"Search"` field, and a group with Filter and New thread.
//!   - Pinned and active thread groups with one level of working or waiting agents, and between
//!     them, under a `Tasks` heading, the threads that own Orbit tasks. Marks stand under the
//!     search's icon, titles under its text, pins under New thread.
//!   - `Settled` collapsible section pushed to the bottom (`mt-auto`) with `36px` slim rows; a
//!     collapsed shelf still shows the open settled thread (`routeThreadOnly`).
//! - Right-click on any row opens the Thread Actions menu (`thread_menu.rs`); double-click
//!   starts inline rename.
//! - Every row is a tab stop; the arrow keys move between rows (`tree.rs`, `attachSidebarTree`).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use conn_desktop::orbit::{OrbitWorkspace, workspace_matches_project};
use conn_state::sidebar_drag::{
    self, DropVerb, OptimisticDrop, Section, SweepAction, order_by_preferred,
};
use conn_state::thread_search::find_search_token_ranges;
use conn_state::{
    LayoutState, MoreState, OrbitTaskPill, SETTLED_MORE_ROW, SETTLED_SHELF_ROW, ShelfInput,
    ShelfView, ShellState, ThreadSelection, ThreadShell, TreeRow, has_orbit_tasks, jump_hint_label,
    jump_hint_number, more_label, search_highlight_index, shelf_view, sort_active, sort_pinned,
};
use conn_theme::{ShellGeometry, Tokens};
use gpui_kit::Focusable as _;
use gpui_kit::TestSupportExt as _;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, Context, Entity, InteractiveElement as _, IntoElement as _,
    MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Transformation, Window, canvas, div, percentage, px,
};

use crate::a11y::ConnA11yExt as _;
use crate::app::{ConnMacApp, PressMode};
use crate::icons;
use crate::panels::chrome::{self, ConnTooltipExt as _, FloatingSurfaceExt as _};
use crate::shell::{
    Beside, CARD_EDGE_PX, MACOS_TRAFFIC_LIGHTS_INSET_PX, inset_card, is_narrow,
    muted_on_outer_shell, window_drag_area,
};
use crate::sidebar::drafts::{DraftSidebar, render_draft_rows, render_draft_undo_notice};
use crate::sidebar::hover_card::render_thread_hover_card;
use crate::sidebar::hover_card_state::RowRectCell;
pub(crate) use crate::sidebar::row_status::{
    Offline, RowStatus, resolve_listed_row_status, status_badge, thread_goal,
};
use crate::sidebar::tree::{RowFocus, SidebarTree, focus_ring};
use crate::sidebar::{ThreadProject, render_project_favicon};
use crate::theme::{hsla, hsla_alpha};
use crate::turning::TurningSlots;

/// From the card's content to what stands in it, so that this is [`chrome::BAR_INSET_PX`] from the
/// painted card's edge.
pub(super) const LIST_INSET_PX: f32 = chrome::BAR_INSET_PX - CARD_EDGE_PX;
/// From a row's shape, as wide as the bar's containers, to its mark: the mark has its centre under
/// that of the search's icon.
pub(super) const ROW_PAD_PX: f32 =
    chrome::BAR_FIELD_PAD_PX + (chrome::BAR_FIELD_ICON_PX - ROW_FAVICON_PX) / 2.0;
/// From a row's shape to its title, which starts under the search's text.
pub(super) const ROW_TITLE_PX: f32 =
    chrome::BAR_FIELD_PAD_PX + chrome::BAR_FIELD_ICON_PX + chrome::BAR_FIELD_GAP_PX;
/// From the mark to the title.
pub(super) const ROW_MARK_GAP_PX: f32 = ROW_TITLE_PX - ROW_PAD_PX - ROW_FAVICON_PX;
/// What stands at a row's end has its centre this far from it, under that of New thread.
const ROW_END_CENTER_PX: f32 = chrome::BAR_CONTROL_PX / 2.0;
/// The slot at a row's end, as wide as the pin, and from there to the row's end.
const ROW_END_SLOT_PX: f32 = 12.0;
pub(super) const ROW_END_PAD_PX: f32 = ROW_END_CENTER_PX - ROW_END_SLOT_PX / 2.0;
/// How far a control reaches out of that slot on either side.
const ROW_END_REACH_PX: f32 = (chrome::BAR_BUTTON_PX - ROW_END_SLOT_PX) / 2.0;
/// From one control at a row's end to the next, as in a bar's group.
const ROW_END_CONTROL_GAP_PX: f32 = 2.0;
/// A 20px badge at a row's end is centred as the pin is; a wider one ends where that one does.
const ROW_END_BADGE_OUTDENT_PX: f32 = -(ROW_END_PAD_PX - (ROW_END_CENTER_PX - 20.0 / 2.0));
/// From a title to what follows it.
pub(super) const ROW_END_GAP_PX: f32 = 6.0;
/// From one thread, with its agents, to the next.
const THREAD_GAP_PX: f32 = 6.0;
/// From a thread to its agent, and from one agent to the next.
const AGENT_GAP_PX: f32 = 2.0;
/// From the bar's containers to the first row, and from a row to the line between two groups.
const LIST_SPACE_PX: f32 = 16.0;
/// Corner radius for sidebar icon controls.
const ROW_RADIUS_PX: f32 = 8.0;
/// `h-9` (`36px`) slim settled rows.
const SLIM_ROW_HEIGHT_PX: f32 = 36.0;
/// `size-7` (`28px`) for `SidebarHeaderIconButton` and `SidebarTrigger`.
const HEADER_ICON_BTN_PX: f32 = 28.0;
/// `gap-1` (`4px`) between the refresh button and Settings at the right of the sidebar header.
const HEADER_TRAILING_GAP_PX: f32 = 4.0;
/// `size-4` (`16px`) for `ProjectFavicon` / `ProjectMonogram` in thread rows.
const ROW_FAVICON_PX: f32 = 16.0;
const BADGE_RADIUS_PX: f32 = 6.5;
/// The side of a status badge's glyph.
const BADGE_GLYPH_PX: f32 = 10.0;
const BADGE_CORNER_INSET_PX: f32 = 1.0;
/// The most of a row its Orbit task pill takes; a longer label is cut so the title stays readable.
const TASK_PILL_MAX_SHARE: f32 = 0.5;
/// From an agent's mark to its title.
const AGENT_MARK_GAP_PX: f32 = 8.0;
/// `text-sm` (`14px` / `20px`) for thread row titles.
const TITLE_FONT_SIZE_PX: f32 = 14.0;
const TITLE_LINE_HEIGHT_PX: f32 = 20.0;
/// `text-xs` (`12px` / `16px`) for search details and the Settled section header.
const META_FONT_SIZE_PX: f32 = 12.0;
const META_LINE_HEIGHT_PX: f32 = 16.0;
/// Left offset inside the railless sidebar header so the toggle sits at `x = 90px`
/// (`--desktop-window-controls-inset`) directly right of the traffic lights.
const SIDEBAR_TOGGLE_LEFT_OFFSET_PX: f32 = MACOS_TRAFFIC_LIGHTS_INSET_PX;
/// Right inset for the Settings button inside the expanded sidebar header (`padding-right: 10px`).
const SIDEBAR_HEADER_RIGHT_INSET_PX: f32 = 10.0;

const FILTER_ID: &str = "sidebar-filter-projects";
const NEW_THREAD_ID: &str = "sidebar-new-thread";

/// Ties the lifetime of the thread a row is built for to the row, which a closure cannot say.
fn row_builder<'a, F>(build: F) -> F
where
    F: Fn(&'a ThreadShell, usize, RowFocus) -> RowCtx<'a>,
{
    build
}

/// What the rows wear beyond what the shell says about their thread.
pub(crate) struct SidebarMarks<'a> {
    /// The threads that carry a jump number while `⌘` is held, in the order of their numbers
    /// (`jumpLabelByKey`); empty while the hints are hidden.
    pub(crate) jump_order: &'a [String],
    /// The threads picked with `⌘`-click and `Shift`-click for a bulk action.
    pub(crate) selection: &'a ThreadSelection,
    /// The Settled shelf.
    pub(crate) shelf: ShelfMarks,
    /// What the server found in the threads' messages.
    pub(crate) search: SearchMarks<'a>,
    /// A drop the server has not caught up with.
    pub(crate) pending_drop: Option<(&'a OptimisticDrop, &'a ThreadShell)>,
    /// The row held and moved over the list.
    pub(crate) drag: Option<DragMarks<'a>>,
    /// The run of rows swept with a Settle or Un-settle button.
    pub(crate) sweep: Option<SweepMarks<'a>>,
}

/// A held row (`dragState`): where it came from, where it would land, and the lists as they
/// would be with it there (`createSidebarSortingStrategy`).
pub(crate) struct DragMarks<'a> {
    pub(crate) held: &'a str,
    pub(crate) from: Section,
    pub(crate) target: Option<Section>,
    pub(crate) pinned: &'a [String],
    pub(crate) tasks: &'a [String],
    pub(crate) active: &'a [String],
    pub(crate) settled: &'a [String],
    /// The held thread owns Orbit tasks: out of Pinned and Settled it lands in Tasks, not Active.
    pub(crate) owns_tasks: bool,
}

/// The rows a sweep covers, and what they will get (`SidebarActionSweep`).
pub(crate) struct SweepMarks<'a> {
    pub(crate) keys: &'a [String],
    pub(crate) action: SweepAction,
}

/// What a row wears while a drag or sweep is going on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum RowDrag {
    #[default]
    None,
    /// The held row, lifted, with the badge of where it would land.
    Held(Option<DropVerb>),
    /// A row the sweep covers.
    Swept(DropVerb),
}

/// The Settled shelf's state (`settledShelfExpanded`, `settledVisibleCount`, `olderSettledShelf`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShelfMarks {
    pub(crate) expanded: bool,
    /// Rows the shelf shows when open.
    pub(crate) visible_count: usize,
    /// Whether an older page is on its way or failed.
    pub(crate) more: MoreState,
}

/// One message hit shown under a result (`ThreadSearchMatchExcerpt`).
#[derive(Clone, Debug)]
pub(crate) struct Excerpt {
    pub(crate) source: conn_contract::OrchestrationThreadSearchSource,
    pub(crate) snippet: String,
}

/// The message search of the sidebar box.
#[derive(Clone, Copy)]
pub(crate) struct SearchMarks<'a> {
    /// The threads listed for their messages, in the order the matches were ranked.
    pub(crate) order: &'a [String],
    /// The hit of each such thread.
    pub(crate) excerpts: &'a std::collections::HashMap<String, Excerpt>,
    /// The query the hits were found for, which lags the box while a search runs.
    pub(crate) matched_query: &'a str,
    /// A search is on its way (`threadSearch.isPending`).
    pub(crate) pending: bool,
    /// No environment could run the search (`threadSearch.failed`).
    pub(crate) failed: bool,
}

/// A verified on-disk bundle update for the sidebar header's download button, and where a
/// click on it stands.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SidebarUpdate<'a> {
    pub(crate) update: &'a crate::update_check::AvailableUpdate,
    pub(crate) state: crate::app::HandoverUiState,
}

/// Renders the thread sidebar column, as wide as its region (`app/regions.rs`).
#[expect(
    clippy::too_many_arguments,
    reason = "renders the sidebar from borrowed shell, layout, search, and theme state"
)]
#[must_use]
pub(crate) fn render_thread_sidebar(
    shell: &ShellState,
    agents: &SidebarAgents<'_>,
    layout: &LayoutState,
    workspaces: &[OrbitWorkspace],
    active_workspace: Option<&str>,
    drafts: &DraftSidebar<'_>,
    marks: &SidebarMarks<'_>,
    search_input: &Entity<InputState>,
    search_highlight: Option<&str>,
    renaming_thread_id: Option<&str>,
    rename_input: &Entity<InputState>,
    filter_menu_open: bool,
    icon_editor: Option<&crate::sidebar::project_icon_editor::ProjectIconEditor>,
    hover: &ThreadHoverView<'_>,
    tree: &mut SidebarTree,
    turning: &TurningSlots,
    update: Option<SidebarUpdate<'_>>,
    tokens: &Tokens,
    geometry: &ShellGeometry,
    window: &mut Window,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    tree.begin();
    turning.begin();
    #[cfg(test)]
    crate::render_stats::rendered(|c| &mut c.sidebar);
    let fg = hsla(tokens.sidebar_foreground);
    let muted = hsla(tokens.sidebar_muted_foreground);
    let hover_bg = hsla(tokens.sidebar_row_hover);
    let has_projects = !shell.projects.is_empty();
    let search_query = search_input.read(cx).value().to_string();
    let has_query = !search_query.trim().is_empty();
    let search_focused = search_input.focus_handle(cx).is_focused(window);

    // 44px transparent header above the inset thread card: Hide sidebar aligned left at `x = 90px`
    // right after traffic-light clearance, Settings aligned right with `10px` right padding.
    // The unboxed refresh button sits `4px` left of Settings only while a verified update waits.
    let update_btn = update.map(|update| render_update_button(update, tokens, cx));
    let header_muted = hsla(muted_on_outer_shell(
        tokens,
        tokens.sidebar_muted_foreground,
    ));
    let sidebar_header = window_drag_area(div())
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(geometry.header_height_px))
        .flex_shrink_0()
        .pl(px(SIDEBAR_TOGGLE_LEFT_OFFSET_PX))
        .pr(px(SIDEBAR_HEADER_RIGHT_INSET_PX))
        .child(
            div()
                .id("sidebar-collapse-btn")
                .test_support()
                .a11y_button("sidebar.collapse", "Hide sidebar")
                .aria_keyshortcuts("Meta+B")
                .flex()
                .items_center()
                .justify_center()
                .size(px(HEADER_ICON_BTN_PX))
                .flex_shrink_0()
                .rounded(px(ROW_RADIUS_PX))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|app, _event, _window, cx| {
                    app.toggle_sidebar(cx);
                }))
                .conn_tooltip("Hide sidebar (⌘B)", tokens)
                .child(icons::chrome(IconName::PanelLeftClose, header_muted)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(HEADER_TRAILING_GAP_PX))
                .flex_shrink_0()
                .children(update_btn)
                .child(
                    div()
                        .id("sidebar-settings-btn")
                        .test_support()
                        .a11y_button("sidebar.settings", "Open settings")
                        .aria_keyshortcuts("Meta+,")
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(HEADER_ICON_BTN_PX))
                        .flex_shrink_0()
                        .rounded(px(ROW_RADIUS_PX))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|app, _event, window, cx| {
                            app.dismiss_thread_hover(cx);
                            app.open_settings(window, cx);
                        }))
                        .conn_tooltip("Settings (⌘,)", tokens)
                        .child(icons::chrome(IconName::Settings, header_muted)),
                ),
        );

    // The button shows the project it filters to (`ProjectFavicon`, `size-4`), else the filter
    // glyph.
    let filter_state = if filter_menu_open {
        chrome::BarButtonState::Open
    } else if active_workspace.is_some() {
        chrome::BarButtonState::On
    } else {
        chrome::BarButtonState::Idle
    };
    let filter_icon = active_workspace
        .and_then(|id| shell.project(id))
        .map_or_else(
            || {
                chrome::bar_icon(FILTER_ID, "superhero/filter.svg", tokens, filter_state)
                    .into_any_element()
            },
            |project| render_project_favicon(project, ROW_FAVICON_PX, tokens).into_any_element(),
        );
    let filter = has_projects.then(|| {
        div()
            .relative()
            .flex_none()
            .child(
                chrome::bar_button(FILTER_ID, tokens, filter_state)
                    .test_support()
                    .a11y_button("sidebar.filter-projects", "Filter by project")
                    .aria_expanded(filter_menu_open)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|app, _event, _window, cx| {
                        cx.stop_propagation();
                        app.toggle_sidebar_filter_menu(cx);
                    }))
                    .conn_tooltip(
                        if active_workspace.is_some() {
                            "Filter by project (active)"
                        } else {
                            "Filter by project"
                        },
                        tokens,
                    )
                    .child(filter_icon),
            )
            .when(filter_menu_open, |slot| {
                slot.child(render_project_filter_menu(
                    shell,
                    active_workspace,
                    tokens,
                    geometry,
                    cx,
                ))
            })
    });
    let new_thread = chrome::bar_button(NEW_THREAD_ID, tokens, chrome::BarButtonState::Idle)
        .test_support()
        .a11y_button("sidebar.new-thread", "New thread")
        .aria_keyshortcuts("Meta+N")
        .on_click(cx.listener(|app, _event, window, cx| {
            app.start_general_draft(Some(window), cx).detach();
        }))
        .conn_tooltip("New thread (⌘N)", tokens)
        .child(chrome::bar_icon(
            NEW_THREAD_ID,
            "superhero/compose.svg",
            tokens,
            chrome::BarButtonState::Idle,
        ));

    let clear = has_query.then(|| {
        chrome::bar_button("sidebar-search-clear", tokens, chrome::BarButtonState::Idle)
            .test_support()
            .a11y_button("sidebar.search.clear", "Clear thread search")
            .on_click(cx.listener(|app, _, window, cx| {
                // Conn gives the keyboard back to the search box (`onClearSearch`, `focus()`).
                app.clear_sidebar_search(true, window, cx);
            }))
            .child(icons::concept("superhero/close.svg", 12.0, muted))
            .into_any_element()
    });
    let search_box = chrome::bar_field(
        tokens,
        search_focused,
        "superhero/search.svg",
        chrome::bar_input(search_input),
        clear,
    )
    .id("sidebar-search")
    .test_support()
    .a11y(gpui_kit::Role::Search, "sidebar.search", "Search threads")
    .cursor_text()
    .text_color(fg)
    // A press beside the text lands in it too.
    .on_mouse_down(
        MouseButton::Left,
        cx.listener(|app, _, window, cx| {
            window.prevent_default();
            app.focus_sidebar_search(window, cx);
        }),
    );

    let top_row = chrome::bar_row(tokens)
        .px(px(LIST_INSET_PX))
        .pt(px(LIST_INSET_PX))
        .relative()
        .child(search_box)
        .child(
            chrome::bar_group(tokens)
                .id("sidebar-tools")
                .test_support()
                .children(filter)
                .child(new_thread),
        )
        .when_some(icon_editor, |row, editor| {
            row.child(
                crate::sidebar::project_icon_editor::render_project_icon_editor(
                    editor, tokens, geometry, cx,
                ),
            )
        });

    // Flat list of threads, scoped to `active_workspace` (either an Orbit workspace or a
    // direct project filter) and live sidebar search when set.
    let now_secs = current_unix_secs();
    let open_id = layout.selected_thread_id.as_deref();
    let ancestor = open_id.and_then(|id| shell.listed_ancestor(id)).or(open_id);
    let selected_id = open_id
        .filter(|id| {
            ancestor
                .is_some_and(|parent| agents.children(parent).iter().any(|(a, _)| a.id() == *id))
        })
        .or(ancestor);
    let row_flags = |thread: &ThreadShell| {
        (
            selected_id == Some(thread.id.as_str()),
            renaming_thread_id == Some(thread.id.as_str()),
        )
    };
    let lists = sidebar_lists(
        shell,
        workspaces,
        active_workspace,
        &search_query,
        marks.search.order,
        marks.pending_drop,
    );
    let settled_expanded = marks.shelf.expanded;
    let shelf = shelf_of(
        &lists,
        shell,
        workspaces,
        active_workspace,
        ancestor,
        settled_expanded,
        marks.shelf.visible_count,
    );
    // A held row shows where it would land: the lists are what they would be with it there.
    let held_lists = marks.drag.as_ref().filter(|_| !has_query).map(|drag| {
        let threads = |ids: &[String]| -> Vec<&ThreadShell> {
            ids.iter().filter_map(|id| shell.find_thread(id)).collect()
        };
        (
            threads(drag.pinned),
            threads(drag.tasks),
            threads(drag.active),
            threads(drag.settled),
        )
    });
    let SidebarLists {
        pinned,
        tasks,
        active,
        settled: settled_threads,
        messages,
        ..
    } = lists;
    let (pinned, tasks, active) = match &held_lists {
        Some((held_pinned, held_tasks, held_active, _)) => {
            (held_pinned.clone(), held_tasks.clone(), held_active.clone())
        }
        None => (pinned, tasks, active),
    };
    // Search lists its results flat, in one list the arrow keys walk (`SidebarSearchResultRow`);
    // the highlighted one is what `Enter` opens.
    let result_ids: Vec<String> = if has_query {
        pinned
            .iter()
            .chain(&tasks)
            .chain(&active)
            .chain(&settled_threads)
            .chain(&messages)
            .map(|thread| thread.id.clone())
            .collect()
    } else {
        Vec::new()
    };
    let highlighted_id = search_highlight_index(&result_ids, search_highlight)
        .and_then(|at| result_ids.get(at).map(String::as_str));

    let mut thread_rows: Vec<gpui_kit::AnyElement> =
        Vec::with_capacity(pinned.len() + tasks.len() + active.len() + drafts.rows.len() + 4);
    // The row of `thread`, whatever list it is in.
    let scale_factor = window.scale_factor();
    let row_of = row_builder(|thread: &ThreadShell, row_key: usize, focus: RowFocus| {
        let (selected, is_renaming) = row_flags(thread);
        RowCtx {
            row_key,
            scale_factor,
            thread,
            project: ThreadProject::of(
                shell,
                thread,
                shell.project_for_thread(&thread.id, &thread.project_id),
            ),
            selected,
            picked: marks.selection.contains(&thread.id),
            jump_hint: jump_hint_number(marks.jump_order, &thread.id).map(jump_hint_label),
            is_renaming,
            unsent_draft: drafts.unsent_threads.contains(&thread.id),
            rename_input,
            hover_open: hover.open_for == Some(thread.id.as_str()),
            executed_model: hover.executed_model,
            hover_rect: hover.rect,
            environment_label: hover.environment_label,
            catalog: hover.catalog,
            environment_icon: hover.environment_icon_of(&thread.id),
            status: agents.thread_status(shell, thread),
            turning,
            drag: row_drag(marks, &thread.id),
            focus,
            tokens,
        }
    });
    let mut next_agent_key = 200_000;
    let mut thread_group = |thread: &ThreadShell,
                            card: gpui_kit::Div,
                            tree: &mut SidebarTree,
                            cx: &mut Context<'_, ConnMacApp>| {
        let mut group = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(AGENT_GAP_PX))
            .child(card);
        for (index, (agent, status)) in agents.children(&thread.id).iter().enumerate() {
            let focus = tree.row(TreeRow::child(agent.id().to_owned(), &thread.id), cx);
            let row_key = next_agent_key;
            next_agent_key += 1;
            let child_el = match agent {
                SidebarAgent::Shell(agent_thread) => {
                    let mut row = row_of(agent_thread, row_key, focus);
                    row.status = Some(agent_activity(row.status, *status));
                    render_subagent(&row, index == 0, cx)
                }
                SidebarAgent::Record(record) => render_subagent_record(
                    &SubagentRecordRow {
                        record,
                        status: *status,
                        row_key,
                        selected: selected_id == Some(record.row_id()),
                        first: index == 0,
                        scale_factor,
                        catalog: hover.catalog,
                        turning,
                        focus,
                        tokens,
                    },
                    cx,
                ),
            };
            group = group.child(child_el);
        }
        group
    };
    if has_query {
        // Search swaps the list for slim result rows, which are not tab stops
        // (`SidebarSearchResultRow`, `tabIndex={-1}`): the keyboard stays in the search box and
        // the arrow keys work the highlight. Drafts return when the search clears.
        let settled_ids: HashSet<&str> = settled_threads
            .iter()
            .chain(&messages)
            .filter(|t| ShellState::is_settled(t))
            .map(|t| t.id.as_str())
            .collect();
        let message_ids: HashSet<&str> = messages.iter().map(|t| t.id.as_str()).collect();
        for (idx, thread) in pinned
            .iter()
            .chain(&tasks)
            .chain(&active)
            .chain(&settled_threads)
            .chain(&messages)
            .enumerate()
        {
            let result = SearchResultRow {
                row_key: idx,
                thread,
                project: ThreadProject::of(
                    shell,
                    thread,
                    shell.project_for_thread(&thread.id, &thread.project_id),
                ),
                settled: settled_ids.contains(thread.id.as_str()),
                open: selected_id == Some(thread.id.as_str()),
                highlighted: highlighted_id == Some(thread.id.as_str()),
                now_secs,
                hover_open: hover.open_for == Some(thread.id.as_str()),
                executed_model: hover.executed_model,
                hover_rect: hover.rect,
                environment_label: hover.environment_label,
                catalog: hover.catalog,
                environment_icon: hover.environment_icon_of(&thread.id),
                // Only a thread listed for its messages shows the message (`searchMatch`).
                excerpt: message_ids
                    .contains(thread.id.as_str())
                    .then(|| marks.search.excerpts.get(&thread.id))
                    .flatten(),
                matched_query: marks.search.matched_query,
                bounds: tree.result_bounds(&thread.id),
                tokens,
            };
            thread_rows.push(render_search_result_row(&result, cx));
        }
    } else {
        thread_rows.extend(render_draft_rows(&drafts.rows, tree, tokens, cx));
        if !drafts.rows.is_empty() && !(pinned.is_empty() && tasks.is_empty() && active.is_empty())
        {
            thread_rows.push(render_group_line("drafts-divider", tokens));
        }
        let dragging = marks.drag.as_ref();
        let held_from = dragging.map(|drag| drag.from);
        let target = dragging.and_then(|drag| drag.target);
        // To a drag, Tasks and Active are one section: which of the two a thread is listed in is
        // Orbit's to say. The held thread's own one is the target.
        let held_in_tasks = dragging.is_some_and(|drag| drag.owns_tasks);
        // `SidebarDragBoundary`: while a row is held, a label opens above each section.
        if dragging.is_some() {
            thread_rows.push(render_drag_boundary(
                "Pinned",
                target == Some(Section::Pinned),
                tokens,
            ));
        }
        for (idx, thread) in pinned.iter().enumerate() {
            let focus = tree.row(TreeRow::leaf(thread.id.clone()), cx);
            let row = row_of(thread, idx, focus);
            let card = render_thread_card(&row, cx);
            thread_rows.push(thread_group(thread, card, tree, cx).into_any_element());
        }
        if held_in_tasks || (dragging.is_some() && !tasks.is_empty()) {
            let lands_here = held_in_tasks && target == Some(Section::Active);
            thread_rows.push(render_drag_boundary("Tasks", lands_here, tokens));
            if held_in_tasks
                && sidebar_drag::placeholder_hint(Section::Active, held_from, tasks.len(), target)
            {
                thread_rows.push(render_section_placeholder("Tasks", lands_here, tokens));
            }
        } else if !tasks.is_empty() {
            thread_rows.push(render_tasks_heading(tree.tasks_heading(), tokens));
        }
        for (idx, thread) in tasks.iter().enumerate() {
            let focus = tree.row(TreeRow::leaf(thread.id.clone()), cx);
            let row = row_of(thread, 50_000 + idx, focus);
            let card = render_thread_card(&row, cx);
            thread_rows.push(thread_group(thread, card, tree, cx).into_any_element());
        }
        if dragging.is_some() {
            let lands_here = !held_in_tasks && target == Some(Section::Active);
            if !held_in_tasks || !active.is_empty() {
                thread_rows.push(render_drag_boundary("Active", lands_here, tokens));
            }
            if !held_in_tasks
                && sidebar_drag::placeholder_hint(Section::Active, held_from, active.len(), target)
            {
                thread_rows.push(render_section_placeholder("Active", lands_here, tokens));
            }
        } else if !active.is_empty() {
            if !tasks.is_empty() {
                thread_rows.push(render_group_line("tasks-divider", tokens));
            } else if !pinned.is_empty() {
                thread_rows.push(render_group_line("pinned-divider", tokens));
            }
        }
        for (idx, thread) in active.iter().enumerate() {
            let focus = tree.row(TreeRow::leaf(thread.id.clone()), cx);
            let row = row_of(thread, 10_000 + idx, focus);
            let card = render_thread_card(&row, cx);
            thread_rows.push(thread_group(thread, card, tree, cx).into_any_element());
        }
    }

    // Settled shelf (`SidebarSectionHeader` in `Sidebar.tsx`): always shown, with its count
    // (Conn shows "Settled 0"), pushed to the bottom of the list with `mt-auto`. Search hides it
    // and lists the settled threads that match among the results.
    let settled_count = shelf.count;
    let shelf_rows: Vec<String> = match &held_lists {
        // The held row sits in the shelf while it would settle there (`projected`).
        Some((_, _, _, held_settled)) => held_settled.iter().map(|t| t.id.clone()).collect(),
        None => shelf.rows.clone(),
    };

    let no_matches = has_query && result_ids.is_empty();

    let mut list_scroll = div()
        .id("sidebar-thread-scroll")
        .test_support()
        .a11y(
            if has_query {
                gpui_kit::Role::ListBox
            } else {
                gpui_kit::Role::List
            },
            "sidebar.thread-list",
            if has_query {
                "Thread search results"
            } else {
                "Threads"
            },
        )
        .track_scroll(tree.scroll())
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        // `TooltipScrollDismissArea`: scrolling the list closes the hover card.
        .on_scroll(cx.listener(|app, _, _, cx| app.dismiss_thread_hover(cx)))
        // The space over the first row scrolls with the list; the bar has its own part of it.
        .pt(px(LIST_SPACE_PX - chrome::BAR_INSET_PX))
        .px(px(LIST_INSET_PX))
        // Rows end inside the card's round corners.
        .mb(px(LIST_INSET_PX))
        .gap(px(THREAD_GAP_PX))
        .children(thread_rows);

    if no_matches {
        list_scroll = list_scroll.child(
            div()
                .px(px(ROW_PAD_PX))
                .py(px(8.0))
                .text_size(px(geometry.ui_font_size_px))
                .line_height(px(geometry.ui_line_height_px))
                .text_color(muted)
                .child(if marks.search.pending {
                    "Searching thread messages…"
                } else if marks.search.failed {
                    "Couldn't search thread messages"
                } else {
                    "No threads found"
                }),
        );
    }

    if !has_query {
        let header_focus = tree.row(TreeRow::group(SETTLED_SHELF_ROW, settled_expanded), cx);
        let header_ring = focus_ring(tokens);
        let header_hover = chrome::hover_fill(tokens);
        // `tone`: `accent` over the drop target, `emphasized` while a row is held.
        let held_row = marks.drag.is_some();
        let header_target =
            marks.drag.as_ref().and_then(|drag| drag.target) == Some(Section::Settled);
        let muted = if header_target {
            hsla(tokens.primary)
        } else if held_row {
            hsla_alpha(tokens.sidebar_foreground, 0.80)
        } else {
            muted
        };
        let settled_header = div()
            .id("sidebar-settled-footer")
            .test_support()
            .a11y_button(
                "sidebar.settled-toggle",
                format!("Settled ({settled_count})"),
            )
            .aria_expanded(settled_expanded)
            .relative()
            .track_focus(&header_focus.handle)
            .focus_visible(move |s| s.shadow(vec![header_ring]))
            .on_key_down(
                cx.listener(|app, event: &gpui_kit::KeyDownEvent, window, cx| {
                    app.sidebar_row_key(SETTLED_SHELF_ROW, event, window, cx);
                }),
            )
            .flex()
            .flex_row()
            .items_center()
            .gap(px(ROW_END_GAP_PX))
            .w_full()
            .h(px(SLIM_ROW_HEIGHT_PX))
            .mt_auto()
            .pl(px(ROW_PAD_PX))
            .pr(px(ROW_END_PAD_PX))
            .flex_shrink_0()
            .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
            .cursor_pointer()
            .text_size(px(META_FONT_SIZE_PX))
            .line_height(px(META_LINE_HEIGHT_PX))
            .text_color(muted)
            .hover(move |s| s.bg(header_hover))
            .on_click(cx.listener(|app, _event, _window, cx| {
                app.toggle_settled_shelf(cx);
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .child("Settled"),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(gpui_kit::FontWeight::NORMAL)
                    .child(settled_count.to_string()),
            )
            .child(icons::caret(settled_expanded, muted))
            .child(measure_row(&header_focus));

        list_scroll = list_scroll.child(settled_header);

        if let Some(drag) = &marks.drag
            && sidebar_drag::placeholder_hint(
                Section::Settled,
                Some(drag.from),
                shelf_rows.len(),
                drag.target,
            )
        {
            list_scroll = list_scroll.child(render_section_placeholder(
                "Settled",
                drag.target == Some(Section::Settled),
                tokens,
            ));
        }

        // A collapsed shelf still shows the open settled thread (`routeThreadOnly`); an open one
        // shows a page of rows, and `Show more` reads the next (`SETTLED_TAIL_*`).
        for (idx, id) in shelf_rows.iter().enumerate() {
            let Some(thread) = shell.find_thread(id) else {
                continue;
            };
            let focus = tree.row(TreeRow::child(thread.id.clone(), SETTLED_SHELF_ROW), cx);
            let row = row_of(thread, 100_000 + idx, focus);
            let card = render_settled_row(&row, cx);
            list_scroll = list_scroll.child(thread_group(thread, card, tree, cx));
        }
        if shelf.has_more(settled_expanded) {
            let focus = tree.row(TreeRow::child(SETTLED_MORE_ROW, SETTLED_SHELF_ROW), cx);
            list_scroll = list_scroll.child(render_show_more(
                &shelf,
                marks.shelf.more,
                focus,
                tokens,
                cx,
            ));
        }
    }

    // The row that had the keyboard may be gone (a settled thread under a collapsed shelf, a
    // discarded draft); the keyboard goes to the row that took its place.
    if let Some(target) = tree.finish(window) {
        window.defer(cx, move |window, cx| window.focus(&target, cx));
    }

    let narrow = is_narrow(f32::from(window.viewport_size().width));
    let card = inset_card(
        tokens,
        geometry,
        Beside {
            left: false,
            right: !narrow,
        },
        div().child(top_row).child(list_scroll).children(
            drafts
                .undo
                .map(|notice| render_draft_undo_notice(notice, drafts.undo_focus, tokens, cx)),
        ),
    );

    div()
        .id("sidebar-column")
        .a11y(
            gpui_kit::Role::Navigation,
            "sidebar.container",
            "Thread sidebar",
        )
        .flex()
        .flex_col()
        .w_full()
        .h_full()
        .flex_shrink_0()
        .child(sidebar_header)
        .child(card)
}

/// The unboxed `28px` refresh button left of Settings, sized and hovered like the gear: a quiet
/// refresh glyph in the gear's muted color while the update waits, the same glyph turning in place while the new
/// version opens, and a static destructive red one when the new version did not start, so a
/// click retries.
fn render_update_button(
    update: SidebarUpdate<'_>,
    tokens: &Tokens,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    use crate::app::HandoverUiState;
    let muted = muted_on_outer_shell(tokens, tokens.sidebar_muted_foreground);
    // `(tint, spinner, ax_label, tooltip)`.
    let (tint, spinner, ax_label, tooltip) = match update.state {
        HandoverUiState::Idle => (
            muted,
            false,
            "Update ready, restart to apply",
            update.update.tooltip_label(),
        ),
        HandoverUiState::WaitingForAgent => (
            muted,
            true,
            "Waiting for an agent before updating, click again to update now",
            "Click again to update now".to_owned(),
        ),
        HandoverUiState::Preparing => (
            muted,
            true,
            "Updating",
            "Opening the new version…".to_owned(),
        ),
        HandoverUiState::Failed => (
            tokens.destructive,
            false,
            "Update failed, click to retry",
            "The new version did not start. Click to try again".to_owned(),
        ),
    };
    let hover_bg = hsla(tokens.sidebar_row_hover);
    let refresh = icons::concept("superhero/refresh.svg", icons::CHROME_ICON_PX, hsla(tint));
    let content = if spinner {
        refresh
            .with_animation(
                "sidebar-update-spin",
                Animation::new(Duration::from_secs(1)).repeat(),
                |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
            )
            .into_any_element()
    } else {
        refresh.into_any_element()
    };

    div()
        .id("sidebar-update-btn")
        .test_support()
        .a11y_button("sidebar.update", ax_label)
        .flex()
        .items_center()
        .justify_center()
        .size(px(HEADER_ICON_BTN_PX))
        .flex_shrink_0()
        .rounded(px(ROW_RADIUS_PX))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|app, _event, window, cx| {
            app.click_update(window, cx);
        }))
        .conn_tooltip(tooltip, tokens)
        .child(content)
        .into_any_element()
}

/// Popover menu listing "All projects" plus every registered project for scoping the sidebar.
fn render_project_filter_menu(
    shell: &ShellState,
    active_workspace: Option<&str>,
    tokens: &Tokens,
    geometry: &ShellGeometry,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let fg = hsla(tokens.popover_foreground);
    let muted = hsla(tokens.muted_foreground);
    let hover_bg = hsla(tokens.shell_highlight);

    let mut menu = div()
        .id("sidebar-project-filter-menu")
        .test_support()
        .w(px(210.0))
        .max_h(px(280.0))
        .overflow_y_scroll()
        .rounded(px(10.0))
        .bg(hsla(tokens.popover))
        .border_1()
        .border_color(hsla(tokens.shell_inner_border))
        .shadow_md()
        .p(px(4.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .floating_surface()
        .dismissed_by_press_on_sheet({
            let app = cx.entity();
            move |_, cx| app.update(cx, |app, cx| app.toggle_sidebar_filter_menu(cx))
        });

    let all_active = active_workspace.is_none();
    menu = menu.child(
        div()
            .id("sidebar-filter-all")
            .test_support()
            .a11y_button("sidebar.filter.all", "All projects")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .h(px(28.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .text_size(px(geometry.ui_font_size_px))
            .line_height(px(geometry.ui_line_height_px))
            .text_color(fg)
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|app, _, _, cx| {
                cx.stop_propagation();
                app.select_workspace(None, cx);
            }))
            .child(div().flex_1().truncate().child("All projects"))
            .child(if all_active {
                icons::concept("superhero/check.svg", 14.0, fg).into_any_element()
            } else {
                div().size(px(14.0)).into_any_element()
            }),
    );

    // The Orbit Projects threads are filed under: the Hub's names, with the Projects whose
    // filings are all older settled threads not yet read.
    let mut filed = std::collections::BTreeMap::new();
    for thread in shell
        .top_level_active_threads()
        .chain(shell.all_settled_threads())
    {
        let filing = shell.orbit_filing(thread);
        if let Some(id) = filing.id() {
            filed.insert(id, ThreadProject::Orbit(filing));
        }
    }
    for project in shell
        .hub_filings()
        .into_iter()
        .flat_map(conn_state::HubFilings::filed_projects)
    {
        filed.insert(
            project.id,
            ThreadProject::Orbit(conn_state::OrbitFiling::Hub(project)),
        );
    }
    let local = shell
        .projects
        .iter()
        .map(|p| (p.id.clone(), p.title.clone(), ThreadProject::Conn(p)));
    let orbit = filed.into_iter().map(|(id, project)| {
        (
            conn_state::orbit_filing_key(id),
            project.name().to_owned(),
            project,
        )
    });
    for (idx, (project_id, title, project)) in local.chain(orbit).enumerate() {
        let is_active = active_workspace == Some(project_id.as_str());
        let project_id_for_icon = project_id.clone();
        menu = menu.child(
            div()
                .id(("sidebar-filter-project", idx))
                .test_support()
                .a11y_button(
                    format!("sidebar.filter.{project_id}"),
                    format!("Filter by {title}"),
                )
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(geometry.ui_font_size_px))
                .line_height(px(geometry.ui_line_height_px))
                .text_color(if is_active { fg } else { muted })
                .hover(move |s| s.bg(hover_bg).text_color(fg))
                .on_click(cx.listener(move |app, _, _, cx| {
                    cx.stop_propagation();
                    app.select_workspace(Some(project_id.clone()), cx);
                }))
                .child(match project {
                    // The Hub's icon for an Orbit Project; a Conn project keeps its own.
                    ThreadProject::Conn(_)
                    | ThreadProject::Orbit(conn_state::OrbitFiling::Hub(_)) => {
                        project.favicon(14.0, tokens).into_any_element()
                    }
                    _ => icons::concept("superhero/folder.svg", 14.0, muted).into_any_element(),
                })
                .child(div().flex_1().min_w_0().truncate().child(title.clone()))
                .when_some(hub_project_id(&project), |row, hub_id| {
                    row.child(
                        div()
                            .id(("sidebar-filter-project-icon", idx))
                            .test_support()
                            .a11y_button(
                                format!("sidebar.filter.{project_id_for_icon}.icon"),
                                format!("Edit icon for {title}"),
                            )
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(18.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .on_click(cx.listener(move |app, _, _, cx| {
                                cx.stop_propagation();
                                app.open_project_icon_editor(hub_id, cx);
                            }))
                            .child(icons::concept("superhero/edit.svg", 12.0, muted)),
                    )
                })
                .child(if is_active {
                    icons::concept("superhero/check.svg", 14.0, fg).into_any_element()
                } else {
                    div().size(px(14.0)).into_any_element()
                }),
        );
    }

    // 4px under the group, whose edge is 2px outside the button's, from the button's right edge.
    // The list may be narrower than the menu, which then moves to stay in the window.
    div()
        .absolute()
        .top(px(chrome::BAR_BUTTON_PX + 2.0 + 4.0))
        .right_0()
        .size_0()
        .child(
            conn_ui::overlay::deferred(
                gpui_kit::anchored()
                    .anchor(gpui_kit::Anchor::TopRight)
                    .snap_to_window_with_margin(px(chrome::BAR_INSET_PX))
                    .child(menu),
            )
            .with_priority(3),
        )
        .into_any_element()
}

/// The Hub Project id of a filter-menu row whose icon the Hub serves and the user may edit.
fn hub_project_id(project: &ThreadProject<'_>) -> Option<i64> {
    match project {
        ThreadProject::Orbit(conn_state::OrbitFiling::Hub(project)) => Some(project.id),
        _ => None,
    }
}

/// `MiddleTruncate`: keeps the branch prefix and its unique tail (`feat/…-fix`).
#[must_use]
pub(crate) fn middle_truncate(value: &str, max_chars: usize) -> String {
    let count = value.chars().count();
    if count <= max_chars || max_chars < 5 {
        return value.to_owned();
    }
    let keep = max_chars - 1;
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let head_str: String = value.chars().take(head).collect();
    let tail_str: String = value.chars().skip(count - tail).collect();
    format!("{head_str}…{tail_str}")
}

/// Shared row context for [`render_thread_card`] and [`render_settled_row`].
struct RowCtx<'a> {
    row_key: usize,
    scale_factor: f32,
    thread: &'a ThreadShell,
    /// The project the row shows ([`ThreadProject::of`]).
    project: ThreadProject<'a>,
    selected: bool,
    /// Picked with `⌘`-click or `Shift`-click for a bulk action (`isSelected`).
    picked: bool,
    /// The jump number shown while `⌘` is held (`jumpHintLabel`), as `⌘3`.
    jump_hint: Option<String>,
    is_renaming: bool,
    /// The thread's composer holds unsent input (`useThreadHasUnsentDraft`).
    unsent_draft: bool,
    rename_input: &'a Entity<InputState>,
    hover_rect: &'a RowRectCell,
    /// This thread's hover flyout is open.
    hover_open: bool,
    executed_model: Option<&'a str>,
    environment_label: Option<&'a str>,
    catalog: &'a conn_state::providers::ModelCatalog,
    /// The machine icon of the environment the thread lives on, for its hover card.
    environment_icon: &'static str,
    status: Option<RowStatus>,
    /// Where the row's badge records itself when it turns.
    turning: &'a TurningSlots,
    /// The row is held, or swept over.
    drag: RowDrag,
    /// What the row needs to take the keyboard.
    focus: RowFocus,
    tokens: &'a Tokens,
}

impl RowCtx<'_> {
    /// `bg-sidebar-row-selected`: picked for a bulk action, or covered by a sweep.
    fn picked_look(&self) -> bool {
        self.picked || matches!(self.drag, RowDrag::Swept(_))
    }

    /// The badge the row wears while it is held or swept.
    fn drop_verb(&self) -> Option<DropVerb> {
        match self.drag {
            RowDrag::None | RowDrag::Held(None) => None,
            RowDrag::Held(Some(verb)) | RowDrag::Swept(verb) => Some(verb),
        }
    }

    /// The row wears the open thread's look.
    fn lit(&self) -> bool {
        self.selected
    }

    /// `aria-selected`: the open thread, or a thread picked for a bulk action.
    fn aria_selected(&self) -> bool {
        self.selected || self.picked
    }
}

/// Sidebar hover flyout inputs from the app.
pub(crate) struct ThreadHoverView<'a> {
    /// Thread whose `ThreadHoverCard` is visible.
    /// Painted bounds of the open row.
    pub(crate) rect: &'a RowRectCell,
    pub(crate) open_for: Option<&'a str>,
    pub(crate) executed_model: Option<&'a str>,
    pub(crate) environment_label: Option<&'a str>,
    /// The provider catalog, for the model's name on the card.
    pub(crate) catalog: &'a conn_state::providers::ModelCatalog,
    /// Where each project and thread of the list lives, when it spans linked environments.
    pub(crate) origins: Option<&'a conn_state::environments::Origins>,
    /// The machine icon of each linked environment, by environment id.
    pub(crate) machine_icons: &'a HashMap<String, &'static str>,
    /// The machine icon of the primary environment's rows.
    pub(crate) primary_machine_icon: &'static str,
}

impl ThreadHoverView<'_> {
    /// The machine icon of the environment a thread lives on (`EnvironmentMachineIcon`).
    fn environment_icon_of(&self, thread_id: &str) -> &'static str {
        match self.origins {
            Some(origins) if origins.is_linked_thread(thread_id) => self
                .machine_icons
                .get(origins.environment_of_thread(thread_id))
                .copied()
                .unwrap_or("superhero/server.svg"),
            _ => self.primary_machine_icon,
        }
    }
}

/// Inline rename field (`ThreadRenameInput`): Enter and blur commit, Escape cancels.
fn render_rename_field(
    rename_input: &Entity<InputState>,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    div()
        .flex_1()
        .min_w_0()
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
                .px_0()
                .text_size(px(TITLE_FONT_SIZE_PX)),
        )
        .into_any_element()
}

/// The look of a row while files are dragged over it (`isFileDragOver`): `ring-1 ring-inset
/// ring-primary/70`, and the hover fill unless the row has a stronger one.
#[derive(Clone, Copy)]
struct DropLook {
    ring: gpui_kit::Hsla,
    fill: Option<gpui_kit::Hsla>,
}

impl DropLook {
    fn new(tokens: &Tokens, has_fill: bool) -> Self {
        Self {
            ring: hsla_alpha(tokens.primary, 0.70),
            fill: (!has_fill).then(|| chrome::hover_fill(tokens)),
        }
    }

    fn apply(self, style: gpui_kit::StyleRefinement) -> gpui_kit::StyleRefinement {
        let style = style.shadow(vec![gpui_kit::BoxShadow {
            color: self.ring,
            offset: gpui_kit::point(px(0.0), px(0.0)),
            blur_radius: px(0.0),
            spread_radius: px(1.0),
            inset: true,
        }]);
        match self.fill {
            Some(fill) => style.bg(fill),
            None => style,
        }
    }
}

/// Right-click opens the Thread Actions menu; double-click starts inline rename; hovering opens
/// the delayed `ThreadHoverCard` flyout and a press closes it.
fn attach_row_interactions(
    row: gpui_kit::Stateful<gpui_kit::Div>,
    ctx: &RowCtx<'_>,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let thread = ctx.thread;
    let is_renaming = ctx.is_renaming;
    let select_id = thread.id.clone();
    let rename_id = thread.id.clone();
    let rename_title = thread.title.clone();
    let menu_id = thread.id.clone();
    let hover_id = thread.id.clone();
    let drop_id = thread.id.clone();
    let press_id = thread.id.clone();
    let draggable = !ShellState::is_child(thread);
    let drop_look = DropLook::new(ctx.tokens, ctx.lit() || ctx.picked);
    let row = row
        // Files dropped on a row go to that thread (`handleThreadFileDrop`).
        .drag_over::<gpui_kit::ExternalPaths>(move |style, _, _, _| drop_look.apply(style))
        .on_drop(cx.listener(
            move |app, dropped: &gpui_kit::ExternalPaths, window, cx| {
                app.thread_files_dropped(&drop_id, dropped.paths().to_vec(), window, cx);
            },
        ))
        .on_hover(cx.listener(move |app, hovered: &bool, _, cx| {
            app.thread_hover_changed(&hover_id, *hovered, cx);
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, event: &gpui_kit::MouseDownEvent, _, cx| {
                app.dismiss_thread_hover(cx);
                // A press that moves `DRAG_DISTANCE_PX` drags the row (`SidebarPointerSensor`);
                // `⌘`, `Shift` and `Ctrl` pick rows instead.
                let m = event.modifiers;
                let plain = !(m.platform || m.control || m.shift || m.alt);
                app.row_pressed(&press_id, event.position, PressMode::Drag, plain && draggable, cx);
            }),
        )
        .when(ctx.hover_open, |row| {
            row.child(render_thread_hover_card(
                thread,
                ctx.project,
                ctx.environment_label,
                ctx.environment_icon,
                ctx.executed_model,
                ctx.catalog,
                ctx.hover_rect,
                cx.entity().downgrade(),
                ctx.tokens,
            ))
        });
    row.on_click(
        cx.listener(move |app, event: &gpui_kit::ClickEvent, window, cx| {
            let modifiers = event.modifiers();
            if event.click_count() >= 2
                && !is_renaming
                && !(modifiers.platform || modifiers.control || modifiers.shift || modifiers.alt)
            {
                app.start_thread_rename(rename_id.clone(), rename_title.clone(), window, cx);
                return;
            }
            app.thread_row_clicked(&select_id, &modifiers, window, cx);
        }),
    )
    .on_mouse_down(
        MouseButton::Right,
        cx.listener(move |app, event: &gpui_kit::MouseDownEvent, _, cx| {
            cx.stop_propagation();
            app.open_row_menu(menu_id.clone(), event.position, cx);
        }),
    )
}

/// The line between two groups of the list, as wide as what is in the rows.
fn render_group_line(id: &'static str, tokens: &Tokens) -> gpui_kit::AnyElement {
    div()
        .id(id)
        .test_support()
        .w_full()
        .flex_none()
        .px(px(ROW_PAD_PX))
        .py(px(LIST_SPACE_PX - THREAD_GAP_PX))
        .child(div().h(px(1.0)).bg(chrome::bar_line(tokens)))
        .into_any_element()
}

/// The heading of the threads that own Orbit tasks: a quiet label with the groups' line after it.
/// It has the height of [`render_drag_boundary`], which takes its place while a row is held.
fn render_tasks_heading(
    bounds: &std::rc::Rc<std::cell::Cell<Option<gpui_kit::Bounds<gpui_kit::Pixels>>>>,
    tokens: &Tokens,
) -> gpui_kit::AnyElement {
    div()
        .relative()
        .child(measure(bounds))
        .id("sidebar-tasks-heading")
        .test_support()
        .a11y_group("sidebar.tasks", "Tasks")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .w_full()
        .h(px(conn_state::sidebar_drag::BOUNDARY_LABEL_HEIGHT_PX))
        .px(px(ROW_PAD_PX))
        .flex_shrink_0()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(META_FONT_SIZE_PX))
                .line_height(px(META_LINE_HEIGHT_PX))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(hsla(tokens.sidebar_muted_foreground))
                .child("Tasks"),
        )
        .child(div().h(px(1.0)).flex_1().bg(chrome::bar_line(tokens)))
        .into_any_element()
}

/// The pill on the row of a thread that owns Orbit tasks: what the primary one is doing, in the
/// warning colour while any of them waits on the user.
fn render_orbit_task_pill(row: &RowCtx<'_>, pill: OrbitTaskPill) -> gpui_kit::AnyElement {
    let tokens = row.tokens;
    let (text, fill) = if pill.attention {
        (
            hsla(tokens.warning_foreground),
            hsla_alpha(tokens.warning, 0.14),
        )
    } else {
        (
            hsla(tokens.sidebar_muted_foreground),
            hsla_alpha(tokens.foreground, 0.07),
        )
    };
    let ax_label = if pill.attention {
        format!("Orbit task needs you: {}", pill.label)
    } else {
        format!("Orbit task: {}", pill.label)
    };
    div()
        .id(("thread-orbit-task", row.row_key))
        .test_support()
        .a11y_group(
            SharedString::from(format!("sidebar.thread.{}.orbit-task", row.thread.id)),
            ax_label,
        )
        .flex_none()
        .max_w(gpui_kit::relative(TASK_PILL_MAX_SHARE))
        .h(px(18.0))
        .px(px(6.0))
        .rounded(px(9.0))
        .bg(fill)
        .text_size(px(10.0))
        .line_height(px(18.0))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(text)
        .truncate()
        .child(pill.label)
        .into_any_element()
}

/// Records where a row is painted, for a menu opened below it and for scrolling it into view.
fn measure_row(focus: &RowFocus) -> gpui_kit::AnyElement {
    measure(&focus.bounds)
}

/// Fills its element and records where that is painted.
fn measure(
    bounds: &std::rc::Rc<std::cell::Cell<Option<gpui_kit::Bounds<gpui_kit::Pixels>>>>,
) -> gpui_kit::AnyElement {
    let bounds = std::rc::Rc::clone(bounds);
    canvas(
        move |painted, _, _| bounds.set(Some(painted)),
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
    .into_any_element()
}

/// The row takes the keyboard (`tabIndex={0}`, an inset ring while focused by keys), and its
/// keys move between rows, open it, rename it or open its menu (`attachSidebarTree`).
fn attach_row_keyboard(
    row_el: gpui_kit::Stateful<gpui_kit::Div>,
    ctx: &RowCtx<'_>,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let key = ctx.thread.id.clone();
    let ring = focus_ring(ctx.tokens);
    row_el
        .relative()
        .track_focus(&ctx.focus.handle)
        .focus_visible(move |s| s.shadow(vec![ring]))
        .on_key_down(
            cx.listener(move |app, event: &gpui_kit::KeyDownEvent, window, cx| {
                app.sidebar_row_key(&key, event, window, cx);
            }),
        )
        .child(measure_row(&ctx.focus))
}

/// What a row wears for the drag or sweep going on (`dropVerb`, `sweepAction`).
fn row_drag(marks: &SidebarMarks<'_>, id: &str) -> RowDrag {
    if let Some(drag) = &marks.drag
        && drag.held == id
    {
        return RowDrag::Held(sidebar_drag::drop_verb(drag.from, drag.target));
    }
    if let Some(sweep) = &marks.sweep
        && sweep.keys.iter().any(|key| key == id)
    {
        return RowDrag::Swept(sweep.action.verb());
    }
    RowDrag::None
}

/// `SidebarDragBoundary`: the label a section gets while a row is held, `h-6` with a rule after
/// it; the section the row would land in shows it in `primary`.
fn render_drag_boundary(
    label: &'static str,
    target: bool,
    tokens: &Tokens,
) -> gpui_kit::AnyElement {
    let (text, rule) = if target {
        (hsla(tokens.primary), hsla_alpha(tokens.primary, 0.50))
    } else {
        (
            hsla_alpha(tokens.sidebar_foreground, 0.80),
            hsla_alpha(tokens.sidebar_foreground, 0.25),
        )
    };
    div()
        .id(SharedString::from(format!("sidebar-drag-boundary-{label}")))
        .test_support()
        .a11y_group(
            SharedString::from(format!("sidebar.drag.boundary.{}", label.to_lowercase())),
            label,
        )
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .w_full()
        .h(px(conn_state::sidebar_drag::BOUNDARY_LABEL_HEIGHT_PX))
        .px(px(ROW_PAD_PX))
        .flex_shrink_0()
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(META_FONT_SIZE_PX))
                .line_height(px(META_LINE_HEIGHT_PX))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(text)
                .child(label),
        )
        .child(div().h(px(1.0)).flex_1().bg(rule))
        .into_any_element()
}

/// `SidebarSectionPlaceholder`: the dashed `h-9` hint an empty section shows while a row is held.
fn render_section_placeholder(
    label: &'static str,
    target: bool,
    tokens: &Tokens,
) -> gpui_kit::AnyElement {
    let (border, fill, text) = if target {
        (
            hsla_alpha(tokens.primary, 0.40),
            Some(hsla_alpha(tokens.primary, 0.05)),
            hsla(tokens.primary),
        )
    } else {
        (
            hsla_alpha(tokens.sidebar_foreground, 0.25),
            None,
            hsla_alpha(tokens.sidebar_foreground, 0.80),
        )
    };
    div()
        .id(SharedString::from(format!("sidebar-placeholder-{label}")))
        .test_support()
        .a11y_group(
            SharedString::from(format!("sidebar.drag.placeholder.{}", label.to_lowercase())),
            label,
        )
        .flex()
        .items_center()
        .justify_center()
        .w_full()
        .h(px(SLIM_ROW_HEIGHT_PX))
        .flex_shrink_0()
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .border_1()
        .border_dashed()
        .border_color(border)
        .when_some(fill, |el, fill| el.bg(fill))
        .text_size(px(META_FONT_SIZE_PX))
        .line_height(px(META_LINE_HEIGHT_PX))
        .text_color(text)
        .child(label)
        .into_any_element()
}

/// `dropVerbBadge`: where the held row would land, or what a sweep will do to a swept row
/// (`h-5 rounded-sm border border-primary/40 bg-primary/10 px-1.5 text-2xs font-medium`).
fn render_drop_badge(verb: DropVerb, tokens: &Tokens) -> gpui_kit::AnyElement {
    let primary = hsla(tokens.primary);
    let icon = match verb {
        DropVerb::Pin => "superhero/pin.svg",
        DropVerb::Unpin => "superhero/unpin.svg",
        DropVerb::Settle => "superhero/check-circle.svg",
        DropVerb::Unsettle => "superhero/undo.svg",
    };
    div()
        .id(SharedString::from(format!(
            "sidebar-drop-badge-{}",
            verb.label()
        )))
        .test_support()
        .a11y_group(SharedString::from("sidebar.drop-verb"), verb.label())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .ml_auto()
        .mr(px(ROW_END_BADGE_OUTDENT_PX))
        .h(px(20.0))
        .px(px(6.0))
        .flex_shrink_0()
        .rounded(px(2.0))
        .border_1()
        .border_color(hsla_alpha(tokens.primary, 0.40))
        .bg(hsla_alpha(tokens.primary, 0.10))
        .text_size(px(10.0))
        .line_height(px(14.0))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(primary)
        .child(icons::concept(icon, 12.0, primary))
        .child(verb.label())
        .into_any_element()
}

/// The footer of the open Settled shelf: `Show N more`, `Loading`, or the retry for an older page
/// that failed (`data-sidebar-row="settled:more"`). Its label is the whole of what it does.
fn render_show_more(
    shelf: &ShelfView,
    state: MoreState,
    focus: RowFocus,
    tokens: &Tokens,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let label = more_label(state, shelf.hidden);
    let muted = hsla(tokens.sidebar_muted_foreground);
    let fg = hsla(tokens.sidebar_foreground);
    let hover_bg = chrome::hover_fill(tokens);
    let ring = focus_ring(tokens);
    let loading = state == MoreState::Loading;
    div()
        .id("sidebar-settled-more")
        .test_support()
        .a11y_button("sidebar.settled-more", label.clone())
        .relative()
        .track_focus(&focus.handle)
        .focus_visible(move |s| s.shadow(vec![ring]))
        .on_key_down(cx.listener(|app, event: &gpui_kit::KeyDownEvent, window, cx| {
            app.sidebar_row_key(SETTLED_MORE_ROW, event, window, cx);
        }))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(ROW_MARK_GAP_PX))
        .w_full()
        .h(px(SLIM_ROW_HEIGHT_PX))
        .px(px(ROW_PAD_PX))
        .flex_shrink_0()
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .text_size(px(TITLE_FONT_SIZE_PX))
        .line_height(px(TITLE_LINE_HEIGHT_PX))
        .text_color(muted)
        .when(!loading, |el| {
            el.cursor_pointer().hover(move |s| s.bg(hover_bg).text_color(fg))
        })
        .on_click(cx.listener(|app, _, _, cx| app.show_more_settled(cx)))
        // Plus means "add", so revealing more uses a chevron.
        .child(icons::sized(IconName::ChevronDown, 16.0, muted))
        .child(label)
        .child(measure_row(&focus))
        .into_any_element()
}

/// `ThreadSearchMatchExcerpt`: who wrote the message and the words of the snippet that matched,
/// on one line under the result's title.
fn render_excerpt(excerpt: &Excerpt, query: &str, tokens: &Tokens) -> gpui_kit::AnyElement {
    use conn_contract::OrchestrationThreadSearchSource as Source;
    let label = conn_state::thread_search::excerpt_label(excerpt.source);
    let tag_color = match excerpt.source {
        Source::User => hsla(tokens.info_foreground),
        Source::Assistant => hsla(tokens.success_foreground),
    };
    let prefix = format!("{label} ");
    let mut highlights: Vec<(std::ops::Range<usize>, gpui_kit::HighlightStyle)> = vec![(
        0..label.len(),
        gpui_kit::HighlightStyle {
            color: Some(tag_color),
            ..gpui_kit::HighlightStyle::default()
        },
    )];
    for range in find_search_token_ranges(&excerpt.snippet, query) {
        highlights.push((
            prefix.len() + range.start..prefix.len() + range.end,
            gpui_kit::HighlightStyle {
                color: Some(hsla(tokens.foreground)),
                font_weight: Some(gpui_kit::FontWeight::SEMIBOLD),
                ..gpui_kit::HighlightStyle::default()
            },
        ));
    }
    let text = format!("{prefix}{}", excerpt.snippet);
    div()
        .w_full()
        .min_w_0()
        .truncate()
        .text_size(px(META_FONT_SIZE_PX))
        .line_height(px(META_LINE_HEIGHT_PX))
        .text_color(hsla_alpha(tokens.muted_foreground, 0.85))
        .child(gpui_kit::StyledText::new(text).with_highlights(highlights))
        .into_any_element()
}

/// The controls at a row's end, [`ROW_END_GAP_PX`] after what stands before them. The last one has
/// its icon in the slot there; none reaches into another.
pub(super) fn row_end_controls(
    controls: impl IntoIterator<Item = gpui_kit::AnyElement>,
) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(ROW_END_CONTROL_GAP_PX))
        .mx(px(-ROW_END_REACH_PX))
        .children(controls)
}

/// A control for [`row_end_controls`]: it reacts in the 24px around its icon, as a bar's button.
pub(super) fn row_end_button(
    id: impl Into<gpui_kit::ElementId>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .size(px(chrome::BAR_BUTTON_PX))
        .rounded(px(chrome::BAR_BUTTON_RADIUS_PX))
        .cursor_pointer()
}

/// What stands between a row's mark and its end: the title and what follows it.
fn row_body() -> gpui_kit::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(ROW_END_GAP_PX))
        .flex_1()
        .min_w_0()
        .h(px(TITLE_LINE_HEIGHT_PX))
}

/// `pinIndicator`: a `12px` pin that turns into the `PinOff` "Unpin thread" button on hover.
fn render_pin_indicator(
    row: &RowCtx<'_>,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let tokens = row.tokens;
    let rest = hsla_alpha(tokens.muted_foreground, 0.65);
    let hover = hsla(tokens.foreground);
    let thread_id = row.thread.id.clone();
    let group = SharedString::from(format!("sidebar-unpin-{}", row.row_key));
    row_end_button(("thread-unpin-btn", row.row_key))
        .a11y_button(
            SharedString::from(format!("sidebar.thread.{}.unpin", row.thread.id)),
            "Unpin thread",
        )
        .group(group.clone())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |app, _, _, cx| {
            cx.stop_propagation();
            app.pin_thread(thread_id.clone(), false, cx);
        }))
        .conn_tooltip("Unpin thread", tokens)
        .child(
            div()
                .group_hover(group.clone(), |s| s.invisible())
                .child(icons::concept("superhero/pin.svg", 12.0, rest)),
        )
        .child(
            div()
                .absolute()
                .inset(px((chrome::BAR_BUTTON_PX - 12.0) / 2.0))
                .invisible()
                .group_hover(group, |s| s.visible())
                .child(icons::concept("superhero/unpin.svg", 12.0, hover)),
        )
        .test_support()
        .into_any_element()
}

/// The agent's own connection, request or goal wins over its current work.
fn agent_activity(own: Option<RowStatus>, activity: RowStatus) -> RowStatus {
    own.filter(|status| status.beats_working_children() && *status != RowStatus::Failed)
        .unwrap_or(activity)
}

/// A live subagent backed by a parent `SubagentRecord` whose child `ThreadShell` is not
/// currently merged into `ShellState` (for example, a remote task on an unlinked or still-
/// connecting Orbit instance, or a native subagent before its shell row arrives).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SidebarAgentRecord {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) provider_instance_id: String,
    pub(crate) child_thread_id: Option<String>,
    pub(crate) remote_child: Option<(String, String)>,
}

impl SidebarAgentRecord {
    pub(crate) fn row_id(&self) -> &str {
        self.remote_child
            .as_ref()
            .map(|(_, thread_id)| thread_id.as_str())
            .or(self.child_thread_id.as_deref())
            .unwrap_or(self.id.as_str())
    }
}

pub(crate) enum SidebarAgent<'a> {
    Shell(&'a ThreadShell),
    Record(SidebarAgentRecord),
}

impl SidebarAgent<'_> {
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Shell(thread) => &thread.id,
            Self::Record(record) => record.row_id(),
        }
    }
}

/// Active direct agents in shell order, followed by live parent `SubagentRecord`s whose child
/// shell is not yet in `ShellState`. A server wait alone never makes a waiting agent row.
pub(crate) struct SidebarAgents<'a> {
    agents: HashMap<&'a str, Vec<(SidebarAgent<'a>, RowStatus)>>,
    /// The environments that are switched on but lost.
    offline: Offline<'a>,
}

impl<'a> SidebarAgents<'a> {
    pub(crate) fn from_subagents<'p, I>(
        shell: &'a ShellState,
        subagents: impl Fn(&str) -> I,
        offline: Offline<'a>,
    ) -> Self
    where
        I: IntoIterator<Item = &'p conn_state::SubagentRecord>,
    {
        use conn_contract::OrchestrationV2PendingRuntimeRequestSummaryKind as RequestKind;
        use conn_state::thread_details::ThreadAgentState;

        let mut evaluated_shell_children: HashSet<(&str, &str)> = HashSet::new();
        let children: Vec<_> = shell
            .every_thread()
            .filter_map(|child| {
                let parent = shell.agent_parent_id(child)?;
                evaluated_shell_children.insert((parent, child.id.as_str()));
                if child.deleted_at.is_some() || child.archived_at.is_some() {
                    return None;
                }
                let state = if ThreadAgentState::needs_parent_record(child) {
                    ThreadAgentState::for_child_records(child, subagents(parent))
                } else {
                    ThreadAgentState::from_shell(child.status)
                };
                let working = (state == ThreadAgentState::Running
                    || (state == ThreadAgentState::Idle
                        && matches!(child.activity_run_status, Some(Some(_)))))
                    && child
                        .pending_runtime_request
                        .as_ref()
                        .is_none_or(|r| r.kind == RequestKind::AuthRefresh);
                Some((parent, child, state, working))
            })
            .collect();
        // A child on a lost machine may have stopped long ago: it holds no parent at Waiting.
        let working_for: HashSet<_> = children
            .iter()
            .filter(|(_, child, _, working)| *working && !offline.holds(&child.id))
            .map(|(parent, _, _, _)| *parent)
            .collect();
        let mut agents: HashMap<&str, Vec<(SidebarAgent<'a>, RowStatus)>> = HashMap::new();
        for (parent, child, state, working) in children {
            let can_wait = match state {
                ThreadAgentState::Stopped | ThreadAgentState::Failed => false,
                ThreadAgentState::Done => conn_state::sidebar_rows::parks_at_idle(child),
                _ => true,
            };
            let has_working_child = || {
                working_for.contains(child.id.as_str())
                    || subagents(&child.id).into_iter().any(|record| {
                        ThreadAgentState::from_item(record.status) == ThreadAgentState::Running
                            && record.remote_child.as_ref().is_some_and(|(_, remote_id)| {
                                shell.find_thread(remote_id).is_none()
                            })
                    })
            };
            let status = if can_wait && has_working_child() {
                RowStatus::Waiting
            } else if working {
                RowStatus::Working
            } else {
                continue;
            };
            let status = if offline.holds(&child.id) {
                RowStatus::Disconnected
            } else {
                status
            };
            agents
                .entry(parent)
                .or_default()
                .push((SidebarAgent::Shell(child), status));
        }
        // Pass 2: include live direct `SubagentRecord`s of listed top-level parents whose child
        // `ThreadShell` is absent from `shell` (e.g., remote tasks on unlinked or still-connecting
        // Orbit instances) or wasn't matched via `agent_parent_id`.
        let mut seen_record_children: HashSet<(&str, String)> = HashSet::new();
        for parent in shell
            .every_thread()
            .filter(|t| t.deleted_at.is_none() && t.archived_at.is_none() && shell.is_listed(t))
        {
            let mut live_records: Vec<&conn_state::SubagentRecord> = subagents(&parent.id)
                .into_iter()
                .filter(|record| record.live())
                .collect();
            if live_records.is_empty() {
                continue;
            }
            live_records.sort_by(|a, b| (&a.started_at, &a.id).cmp(&(&b.started_at, &b.id)));
            for record in live_records {
                let remote_env = record.remote_child.as_ref().map(|(env, _)| env.as_str());
                let child_id = record
                    .remote_child
                    .as_ref()
                    .map(|(_, tid)| tid.as_str())
                    .or(record.child_thread_id.as_deref());
                let dedupe_key = child_id.unwrap_or(record.id.as_str());
                if evaluated_shell_children.contains(&(parent.id.as_str(), dedupe_key)) {
                    continue;
                }
                if let Some(cid) = child_id
                    && let Some((found, found_env)) = shell.find_thread_with_environment(cid)
                    && match remote_env {
                        Some(env) => found_env == Some(env),
                        None => {
                            found_env
                                == shell
                                    .find_thread_with_environment(&parent.id)
                                    .and_then(|(_, env)| env)
                        }
                    }
                {
                    if found.deleted_at.is_some()
                        || found.archived_at.is_some()
                        || shell.is_listed(found)
                    {
                        continue;
                    }
                    let state = if ThreadAgentState::needs_parent_record(found) {
                        ThreadAgentState::for_child_records(found, subagents(&parent.id))
                    } else {
                        ThreadAgentState::from_shell(found.status)
                    };
                    let working = (state == ThreadAgentState::Running
                        || (state == ThreadAgentState::Idle
                            && matches!(found.activity_run_status, Some(Some(_)))))
                        && found
                            .pending_runtime_request
                            .as_ref()
                            .is_none_or(|r| r.kind == RequestKind::AuthRefresh);
                    if working && seen_record_children.insert((parent.id.as_str(), cid.to_owned()))
                    {
                        let status = if offline.holds(&found.id) {
                            RowStatus::Disconnected
                        } else {
                            RowStatus::Working
                        };
                        agents
                            .entry(parent.id.as_str())
                            .or_default()
                            .push((SidebarAgent::Shell(found), status));
                    }
                    continue;
                }
                if !seen_record_children.insert((parent.id.as_str(), dedupe_key.to_owned())) {
                    continue;
                }
                let disconnected = match remote_env {
                    Some(env) => {
                        let primary = offline.origins.is_some_and(|o| o.primary_id() == env);
                        (primary && offline.primary) || offline.linked.contains(env)
                    }
                    None => offline.holds(&parent.id),
                };
                let status = if disconnected {
                    RowStatus::Disconnected
                } else if record.status == conn_state::TurnItemStatus::Waiting {
                    RowStatus::Waiting
                } else {
                    RowStatus::Working
                };
                agents.entry(parent.id.as_str()).or_default().push((
                    SidebarAgent::Record(SidebarAgentRecord {
                        id: record.id.clone(),
                        title: record.title.clone(),
                        provider_instance_id: record.provider_instance_id.clone(),
                        child_thread_id: record.child_thread_id.clone(),
                        remote_child: record.remote_child.clone(),
                    }),
                    status,
                ));
            }
        }
        Self { agents, offline }
    }

    pub(crate) fn children(&self, id: &str) -> &[(SidebarAgent<'a>, RowStatus)] {
        self.agents.get(id).map_or(&[], Vec::as_slice)
    }

    /// Resolve the child on its own machine. A remote task may arrive before its shell, and
    /// an equally named thread on another machine must not lend it a request or a goal.
    pub(crate) fn agent_status(
        &self,
        shell: &ShellState,
        parent: &str,
        child: &str,
        remote: Option<&str>,
        state: conn_state::thread_details::ThreadAgentState,
    ) -> Option<RowStatus> {
        let fallback = RowStatus::from_agent(state);
        let origins = self.offline.origins;
        let environment = remote.or_else(|| origins.map(|o| o.environment_of_thread(parent)));
        if environment.is_none() && self.offline.primary {
            return Some(RowStatus::Disconnected);
        }
        if let Some(environment) = environment {
            let primary = origins.is_some_and(|o| o.primary_id() == environment);
            if (primary && self.offline.primary) || self.offline.linked.contains(environment) {
                return Some(RowStatus::Disconnected);
            }
            if origins.is_none_or(|o| o.environment_of_thread(child) != environment) {
                return fallback;
            }
        }
        let Some(thread) = shell.find_thread(child) else {
            return fallback;
        };
        let status = self.thread_status(shell, thread);
        if let Some((_, activity)) = self
            .children(parent)
            .iter()
            .find(|(agent, _)| agent.id() == child)
        {
            return Some(agent_activity(status, *activity));
        }
        status.or(fallback)
    }

    /// The status of a listed thread's row. A lost connection beats everything; the user's
    /// requests, the goal's state and a failure beat a working agent, which otherwise turns the
    /// row Waiting.
    pub(crate) fn thread_status(
        &self,
        shell: &ShellState,
        thread: &ThreadShell,
    ) -> Option<RowStatus> {
        if self.offline.holds(&thread.id) {
            return Some(RowStatus::Disconnected);
        }
        let status = resolve_listed_row_status(thread, shell.subagent_request(&thread.id));
        if status.is_some_and(RowStatus::beats_working_children) {
            return status;
        }
        if self
            .children(&thread.id)
            .iter()
            .any(|(_, s)| *s == RowStatus::Working)
        {
            Some(RowStatus::Waiting)
        } else {
            status
        }
    }
}

impl RowCtx<'_> {
    fn surfaces(&self) -> (gpui_kit::Hsla, gpui_kit::Hsla) {
        let tokens = self.tokens;
        if self.lit() || matches!(self.drag, RowDrag::Held(_)) {
            let active = chrome::selected_fill(tokens);
            (active, active)
        } else if self.picked_look() {
            let picked = hsla(tokens.sidebar_row_selected);
            (picked, picked)
        } else if self.unsent_draft {
            (unsent_surface(tokens), unsent_surface_hover(tokens.warning))
        } else {
            (gpui_kit::transparent_black(), chrome::hover_fill(tokens))
        }
    }
}

fn row_surface(
    card: gpui_kit::Stateful<gpui_kit::Div>,
    row: &RowCtx<'_>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (rest, hover) = row.surfaces();
    card.bg(rest)
        .hover(move |s| s.bg(hover))
        .when(matches!(row.drag, RowDrag::Held(_)), |s| s.shadow_lg())
}

/// GPUI clips elements to rectangles. Clip the mark to the part outside the circular badge,
/// joining adjacent scanlines of equal width so the uncut portion paints in one piece.
fn clipped_row_mark<E: gpui_kit::IntoElement>(scale: f32, mark: impl Fn() -> E) -> gpui_kit::Div {
    let side = (ROW_FAVICON_PX * scale).round() as i32;
    let visible_width = |y: i32| {
        let dy = (y as f32 + 0.5) / scale - BADGE_CORNER_INSET_PX;
        if dy >= BADGE_RADIUS_PX {
            return side;
        }
        let chord = (BADGE_RADIUS_PX.powi(2) - dy.powi(2)).sqrt();
        ((ROW_FAVICON_PX - BADGE_CORNER_INSET_PX - chord) * scale).round() as i32
    };
    let mut clipped = div().relative().size(px(ROW_FAVICON_PX));
    let mut top = 0;
    while top < side {
        let width = visible_width(top);
        let mut bottom = top + 1;
        while bottom < side && visible_width(bottom) == width {
            bottom += 1;
        }
        let offset = px(top as f32 / scale);
        clipped = clipped.child(
            div()
                .absolute()
                .top(offset)
                .left_0()
                .w(px(width as f32 / scale))
                .h(px((bottom - top) as f32 / scale))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .top(-offset)
                        .left_0()
                        .size(px(ROW_FAVICON_PX))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(mark()),
                ),
        );
        top = bottom;
    }
    clipped
}

fn row_mark<E: gpui_kit::IntoElement>(
    row: &RowCtx<'_>,
    mark: impl Fn() -> E,
) -> gpui_kit::AnyElement {
    let tokens = row.tokens;
    let slot = div().id(("sidebar-mark", row.row_key));
    #[cfg(test)]
    let slot = slot.test_support().a11y_group(
        format!("test.sidebar.mark.{}", row.thread.id),
        format!("Thread mark: {}", row.thread.id),
    );
    badged_mark(
        slot,
        mark,
        BadgeOwner::Sidebar(row.row_key, row.thread),
        row.status,
        Some(row.turning),
        row.scale_factor,
        tokens,
    )
}

pub(crate) enum BadgeOwner<'a> {
    Sidebar(usize, &'a ThreadShell),
    Agent { ax_id: String, title: &'a str },
}

/// Keep element ids and accessibility on the slot, never on the repeated clip slices.
pub(crate) fn badged_mark<E: gpui_kit::IntoElement>(
    slot: impl gpui_kit::ParentElement + gpui_kit::Styled + gpui_kit::IntoElement,
    mark: impl Fn() -> E,
    owner: BadgeOwner<'_>,
    status: Option<RowStatus>,
    turning: Option<&TurningSlots>,
    scale: f32,
    tokens: &Tokens,
) -> gpui_kit::AnyElement {
    let slot = slot
        .relative()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(ROW_FAVICON_PX));
    let Some(status) = status else {
        return slot.child(mark()).into_any_element();
    };
    let Some(badge) = status_badge(status, tokens) else {
        return slot.child(mark()).into_any_element();
    };
    let (id, ax_id, title, goal) = match owner {
        BadgeOwner::Sidebar(key, thread) => (
            gpui_kit::ElementId::from(("sidebar-status", key)),
            format!("sidebar.thread.{}.status", thread.id),
            thread.title.as_str(),
            thread_goal(thread),
        ),
        BadgeOwner::Agent { ax_id, title } => ("agent-status".into(), ax_id, title, None),
    };
    // A turning glyph is a Core Animation layer (`crate::turning`); its slot keeps the place.
    let icon = if let Some(slots) = turning.filter(|_| status.turns()) {
        slots
            .slot(badge.glyph, hsla(badge.color), px(BADGE_GLYPH_PX))
            .into_any_element()
    } else {
        icons::concept(badge.glyph, BADGE_GLYPH_PX, hsla(badge.color)).into_any_element()
    };
    #[cfg(test)]
    let icon = div()
        .id(badge.glyph)
        .test_support()
        .flex_none()
        .size(px(BADGE_GLYPH_PX))
        .child(icon);
    slot.child(clipped_row_mark(scale, mark))
        .child(
            div()
                .id(id)
                .test_support()
                .a11y(
                    gpui_kit::Role::Image,
                    ax_id,
                    format!("{}: {}", badge.label, title),
                )
                .absolute()
                .top(px(BADGE_CORNER_INSET_PX - BADGE_RADIUS_PX))
                .right(px(BADGE_CORNER_INSET_PX - BADGE_RADIUS_PX))
                .size(px(2.0 * BADGE_RADIUS_PX))
                .flex()
                .items_center()
                .justify_center()
                .when_some(
                    matches!(status, RowStatus::Goal(_))
                        .then_some(goal)
                        .flatten()
                        .map(|goal| goal.objective.trim()),
                    |badge, objective| badge.conn_tooltip(format!("Goal: {objective}"), tokens),
                )
                .child(icon),
        )
        .into_any_element()
}

/// The line from the middle of the thread's mark to 6px before an agent's. Each elbow ends at its
/// row's middle; one after another agent starts above that agent's elbow, so the line is unbroken.
fn render_agent_guide(first: bool, tokens: &Tokens) -> gpui_kit::Div {
    const TO_MARK_PX: f32 = 6.0;
    const RADIUS_PX: f32 = 6.0;
    const HALF_LINE_PX: f32 = 0.5;
    let left = ROW_PAD_PX + ROW_FAVICON_PX / 2.0 - HALF_LINE_PX;
    div()
        .absolute()
        .left(px(left))
        .top(px(if first { -5.0 } else { -26.0 }))
        .w(px(ROW_TITLE_PX - TO_MARK_PX - left))
        .h(px(if first { 23.0 } else { 44.0 }))
        .border_l_1()
        .border_b_1()
        .rounded_bl(px(RADIUS_PX))
        .border_color(hsla(conn_theme::color_mix_srgb(
            tokens.sidebar_muted_foreground,
            0.35,
            tokens.sidebar,
        )))
}

fn render_subagent(
    row: &RowCtx<'_>,
    first: bool,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let t = row.thread;
    let muted = hsla(row.tokens.sidebar_muted_foreground);
    let model =
        conn_state::SubagentModel::from_selection(&t.provider_instance_id, &t.model_selection);
    let (driver, _) = crate::chat::subagent_provider(
        &t.provider_instance_id,
        row.catalog.driver_for_instance(&t.provider_instance_id),
        Some(&model),
        row.catalog,
    );
    let mark = row_mark(row, || {
        div()
            .opacity(0.85)
            .child(icons::provider_mark(&driver, 14.0, muted))
    });
    let title = if row.is_renaming {
        render_rename_field(row.rename_input, cx)
    } else {
        div()
            .min_w_0()
            .flex_1()
            .truncate()
            .child(t.title.clone())
            .into_any_element()
    };
    let el = div()
        .id(("subagent-row", row.row_key))
        .a11y(
            gpui_kit::Role::ListItem,
            format!("sidebar.subagent.{}", t.id),
            t.title.clone(),
        )
        .aria_selected(row.aria_selected())
        .relative()
        .flex()
        .items_center()
        .w_full()
        .h(px(SLIM_ROW_HEIGHT_PX))
        .pl(px(ROW_TITLE_PX))
        .pr(px(if row.jump_hint.is_some() {
            ROW_END_PAD_PX
        } else {
            ROW_END_CENTER_PX
        }))
        .gap(px(AGENT_MARK_GAP_PX))
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .cursor_pointer()
        .text_size(px(TITLE_FONT_SIZE_PX))
        .line_height(px(TITLE_LINE_HEIGHT_PX))
        .text_color(muted)
        .when(row.selected, |s| {
            s.text_color(hsla(row.tokens.foreground))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
        })
        .child(render_agent_guide(first, row.tokens))
        .child(mark)
        .child(title)
        .children(
            row.jump_hint
                .as_ref()
                .map(|label| render_jump_hint(row, label)),
        );
    attach_row_keyboard(
        attach_row_interactions(row_surface(el, row), row, cx),
        row,
        cx,
    )
    .test_support()
    .into_any_element()
}

struct SubagentRecordRow<'a> {
    record: &'a SidebarAgentRecord,
    status: RowStatus,
    row_key: usize,
    selected: bool,
    first: bool,
    scale_factor: f32,
    catalog: &'a conn_state::providers::ModelCatalog,
    turning: &'a TurningSlots,
    focus: RowFocus,
    tokens: &'a Tokens,
}

fn render_subagent_record(
    row: &SubagentRecordRow<'_>,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let record = row.record;
    let tokens = row.tokens;
    let muted = hsla(tokens.sidebar_muted_foreground);
    let (driver, _) = crate::chat::subagent_provider(
        &record.provider_instance_id,
        row.catalog
            .driver_for_instance(&record.provider_instance_id),
        None,
        row.catalog,
    );
    let row_id = record.row_id().to_owned();
    let slot = div().id(("sidebar-mark", row.row_key));
    #[cfg(test)]
    let slot = slot.test_support().a11y_group(
        format!("test.sidebar.mark.{row_id}"),
        format!("Thread mark: {row_id}"),
    );
    let mark = badged_mark(
        slot,
        || {
            div()
                .opacity(0.85)
                .child(icons::provider_mark(&driver, 14.0, muted))
        },
        BadgeOwner::Agent {
            ax_id: format!("sidebar.thread.{row_id}.status"),
            title: &record.title,
        },
        Some(row.status),
        Some(row.turning),
        row.scale_factor,
        tokens,
    );
    let (rest, hover) = if row.selected {
        let active = chrome::selected_fill(tokens);
        (active, active)
    } else {
        (gpui_kit::transparent_black(), chrome::hover_fill(tokens))
    };
    let ring = focus_ring(tokens);
    let openable = record.remote_child.is_some() || record.child_thread_id.is_some();
    let mut el = div()
        .id(("subagent-row", row.row_key))
        .a11y(
            gpui_kit::Role::ListItem,
            format!("sidebar.subagent.{row_id}"),
            record.title.clone(),
        )
        .aria_selected(row.selected)
        .relative()
        .flex()
        .items_center()
        .w_full()
        .h(px(SLIM_ROW_HEIGHT_PX))
        .pl(px(ROW_TITLE_PX))
        .pr(px(ROW_END_CENTER_PX))
        .gap(px(AGENT_MARK_GAP_PX))
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .bg(rest)
        .hover(move |s| s.bg(hover))
        .when(openable, |s| s.cursor_pointer())
        .text_size(px(TITLE_FONT_SIZE_PX))
        .line_height(px(TITLE_LINE_HEIGHT_PX))
        .text_color(muted)
        .when(row.selected, |s| {
            s.text_color(hsla(tokens.foreground))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
        })
        .track_focus(&row.focus.handle)
        .focus_visible(move |s| s.shadow(vec![ring]))
        .child(render_agent_guide(row.first, tokens))
        .child(mark)
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .child(record.title.clone()),
        )
        .child(measure_row(&row.focus));
    let click_remote = record.remote_child.clone();
    let click_child = record.child_thread_id.clone();
    if openable {
        el = el.on_click(cx.listener(move |app, _, _, cx| {
            if let Some((environment, thread_id)) = &click_remote {
                app.open_remote_child(environment, thread_id, cx);
            } else if let Some(thread_id) = &click_child {
                app.select_thread(thread_id.clone(), cx);
            }
        }));
    }
    let key_id = row_id;
    let key_remote = record.remote_child.clone();
    let key_child = record.child_thread_id.clone();
    el.on_key_down(
        cx.listener(move |app, event: &gpui_kit::KeyDownEvent, window, cx| {
            if conn_state::is_activation_key(&event.keystroke.key) {
                if let Some((environment, thread_id)) = &key_remote {
                    cx.stop_propagation();
                    app.open_remote_child(environment, thread_id, cx);
                    return;
                }
                if let Some(thread_id) = &key_child {
                    cx.stop_propagation();
                    app.select_thread(thread_id.clone(), cx);
                    return;
                }
            }
            app.sidebar_row_key(&key_id, event, window, cx);
        }),
    )
    .test_support()
    .into_any_element()
}

fn render_thread_card(row: &RowCtx<'_>, cx: &mut Context<'_, ConnMacApp>) -> gpui_kit::Div {
    let tokens = row.tokens;
    let thread = row.thread;
    let fg = hsla(tokens.foreground);
    let muted = hsla(tokens.muted_foreground);
    let is_pinned = thread.pinned_at.as_ref().is_some_and(Option::is_some);
    let regenerating = thread
        .title_regeneration
        .as_ref()
        .is_some_and(Option::is_some);
    let group = SharedString::from(format!("sidebar-row-{}", row.row_key));

    let mark = row_mark(row, || row.project.favicon(ROW_FAVICON_PX, tokens));
    let title = || {
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_size(px(TITLE_FONT_SIZE_PX))
            .line_height(px(TITLE_LINE_HEIGHT_PX))
            .text_color(hsla(conn_theme::color_mix_srgb(
                tokens.foreground,
                0.68,
                tokens.sidebar,
            )))
            .when(row.selected, |s| {
                s.font_weight(gpui_kit::FontWeight::MEDIUM).text_color(fg)
            })
            .when(regenerating, |s| s.opacity(0.55))
            .child(thread.title.clone())
    };

    // Hover-only icon-only settle control (`CircleCheckIcon`, `size-3.5`).
    let settle_id = thread.id.clone();
    let press_id = thread.id.clone();
    let settle_group = SharedString::from(format!("thread-settle-icon-{}", row.row_key));
    let settle_btn = row_end_button(("thread-settle-btn", row.row_key))
        .a11y_button(
            SharedString::from(format!("sidebar.thread.{}.settle", thread.id)),
            "Settle thread",
        )
        .invisible()
        .group_hover(group.clone(), |s| s.visible())
        .group(settle_group.clone())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, event: &gpui_kit::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                // Dragging on from the button sweeps the rows below or above it.
                app.row_pressed(
                    &press_id,
                    event.position,
                    PressMode::Sweep(SweepAction::Settle),
                    true,
                    cx,
                );
            }),
        )
        .on_click(cx.listener(move |app, _, _, cx| {
            cx.stop_propagation();
            if !app.click_suppressed() {
                app.settle_thread(settle_id.clone(), true, cx);
            }
        }))
        .conn_tooltip("Settle thread", tokens)
        // Only the icon highlights on hover, with no background (`text-muted-foreground
        // hover:text-foreground`).
        .child(
            icons::concept("superhero/check-circle.svg", 14.0, muted)
                .group_hover(settle_group, move |s| s.text_color(fg)),
        )
        .test_support()
        .into_any_element();
    // While `⌘` is held the jump number takes the row's end, and the controls there are hidden
    // (`JUMP_HINT_SLOT_CLASS_NAME`); so does what a drop would do.
    let badge = match (&row.jump_hint, row.drop_verb()) {
        (_, Some(verb)) => Some(render_drop_badge(verb, tokens)),
        (Some(label), None) => Some(render_jump_hint(row, label)),
        (None, None) => None,
    };
    let settles = badge.is_none() && !matches!(row.drag, RowDrag::Held(_));
    let discard = (row.unsent_draft && row.jump_hint.is_none())
        .then(|| render_discard_thread_draft_button(row, &group, cx));
    let pin = (badge.is_none() && is_pinned).then(|| render_pin_indicator(row, cx));
    let settle = settles.then_some(settle_btn);
    // The pin is always at the row's end, so in a pinned row Settle stands before it: over the
    // title's end, or in a place of its own beside Discard and the rename field.
    let over_title = pin.is_some() && !row.is_renaming && !row.unsent_draft;
    let (settle_over_title, settle) = if over_title {
        (settle, None)
    } else {
        (None, settle)
    };
    let body = match settle_over_title {
        // The title runs up to the pin at rest and gives way to Settle under the pointer. GPUI lays
        // nothing out again on hover, so both are laid out and one of them is painted.
        Some(settle) => row_body()
            .relative()
            .child(
                row_body()
                    .absolute()
                    .inset_0()
                    .group_hover(group.clone(), |s| s.invisible())
                    .child(title()),
            )
            .child(
                row_body()
                    .absolute()
                    .inset_0()
                    // The pin's 24px start where this ends.
                    .pr(px(ROW_END_REACH_PX + ROW_END_CONTROL_GAP_PX))
                    .invisible()
                    .group_hover(group.clone(), |s| s.visible())
                    .child(title())
                    .child(row_end_controls([settle])),
            ),
        None => row_body()
            .child(if row.is_renaming {
                render_rename_field(row.rename_input, cx)
            } else {
                title().into_any_element()
            })
            .children(row.unsent_draft.then(|| render_unsent_indicator(row))),
    };
    let controls: Vec<_> = [discard, settle, pin].into_iter().flatten().collect();
    // The rename field needs the room.
    let task_pill = OrbitTaskPill::for_thread(thread)
        .filter(|_| !row.is_renaming)
        .map(|pill| render_orbit_task_pill(row, pill));

    let body = body.ml(px(ROW_MARK_GAP_PX - ROW_END_GAP_PX));
    #[cfg(test)]
    let body = body
        .id(("sidebar-title", row.row_key))
        .test_support()
        .a11y_group(
            format!("test.sidebar.title.{}", thread.id),
            format!("Thread title: {}", thread.id),
        );

    let mut card = div()
        .id(("thread-row", row.row_key))
        .a11y(
            gpui_kit::Role::ListItem,
            SharedString::from(format!("sidebar.thread.{}", thread.id)),
            thread.title.clone(),
        )
        .aria_selected(row.aria_selected())
        .group(group)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(ROW_END_GAP_PX))
        .w_full()
        .h(px(SLIM_ROW_HEIGHT_PX))
        .pl(px(ROW_PAD_PX))
        .pr(px(ROW_END_PAD_PX))
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .cursor_pointer()
        .child(mark)
        .child(body)
        .children(task_pill)
        .children((!controls.is_empty()).then(|| row_end_controls(controls)))
        .children(badge);

    card = attach_row_keyboard(attach_row_interactions(card, row, cx), row, cx);

    card = row_surface(card, row);
    div().w_full().child(card.test_support())
}

/// Settled row (`SidebarThreadRow.tsx` slim variant): grayscale `opacity-40`
/// favicon that regains color on hover, single-line muted title and hover-only Un-settle button.
fn render_settled_row(row: &RowCtx<'_>, cx: &mut Context<'_, ConnMacApp>) -> gpui_kit::Div {
    let tokens = row.tokens;
    let thread = row.thread;
    let fg = hsla(tokens.foreground);
    let secondary = hsla(tokens.sidebar_muted_foreground);
    let muted = hsla(tokens.muted_foreground);
    let group = SharedString::from(format!("sidebar-row-{}", row.row_key));

    // GPUI has no grayscale filter; `opacity-40` carries the muted look and hover restores it.
    let favicon_slot = row_mark(row, || {
        div()
            .opacity(0.4)
            .group_hover(group.clone(), |s| s.opacity(1.0))
            .child(row.project.favicon(ROW_FAVICON_PX, tokens))
    });

    let title_el = if row.is_renaming {
        render_rename_field(row.rename_input, cx)
    } else {
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_size(px(TITLE_FONT_SIZE_PX))
            .line_height(px(TITLE_LINE_HEIGHT_PX))
            .font_weight(gpui_kit::FontWeight::NORMAL)
            .text_color(if row.lit() { fg } else { secondary })
            .group_hover(group.clone(), move |s| s.text_color(fg))
            .when(
                thread
                    .title_regeneration
                    .as_ref()
                    .is_some_and(Option::is_some),
                |s| s.opacity(0.55),
            )
            .child(thread.title.clone())
            .into_any_element()
    };

    let unsent_discard = (row.unsent_draft && row.jump_hint.is_none())
        .then(|| render_discard_thread_draft_button(row, &group, cx));
    let unsettle_id = thread.id.clone();
    let press_id = thread.id.clone();
    let unsettle_btn = row_end_button(("thread-unsettle-btn", row.row_key))
        .a11y_button(
            SharedString::from(format!("sidebar.thread.{}.unsettle", thread.id)),
            "Un-settle thread",
        )
        .invisible()
        .group_hover(group.clone(), |s| s.visible())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |app, event: &gpui_kit::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                app.row_pressed(
                    &press_id,
                    event.position,
                    PressMode::Sweep(SweepAction::Unsettle),
                    true,
                    cx,
                );
            }),
        )
        .on_click(cx.listener(move |app, _, _, cx| {
            cx.stop_propagation();
            if !app.click_suppressed() {
                app.settle_thread(unsettle_id.clone(), false, cx);
            }
        }))
        .conn_tooltip("Un-settle thread", tokens)
        .child(icons::concept("superhero/undo.svg", 14.0, muted))
        .test_support()
        .into_any_element();

    let mut slim = div()
        .id(("thread-row", row.row_key))
        .a11y(
            gpui_kit::Role::ListItem,
            SharedString::from(format!("sidebar.thread.{}", thread.id)),
            thread.title.clone(),
        )
        .aria_selected(row.aria_selected())
        .group(group)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(ROW_END_GAP_PX))
        .w_full()
        .h(px(SLIM_ROW_HEIGHT_PX))
        .pl(px(ROW_PAD_PX))
        .pr(px(ROW_END_PAD_PX))
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .cursor_pointer()
        .child(
            row_body()
                .gap(px(ROW_MARK_GAP_PX))
                .child(favicon_slot)
                .child(title_el),
        )
        .children(row.unsent_draft.then(|| render_unsent_indicator(row)));
    let (unsettle, badge) = match (&row.jump_hint, row.drop_verb()) {
        (_, Some(verb)) => (None, Some(render_drop_badge(verb, tokens))),
        (Some(label), None) => (None, Some(render_jump_hint(row, label))),
        (None, None) if matches!(row.drag, RowDrag::Held(_)) => (None, None),
        (None, None) => (Some(unsettle_btn), None),
    };
    let controls: Vec<_> = [unsent_discard, unsettle].into_iter().flatten().collect();
    slim = slim
        .children((!controls.is_empty()).then(|| row_end_controls(controls)))
        .children(badge);
    slim = attach_row_keyboard(attach_row_interactions(slim, row, cx), row, cx);
    div().w_full().child(row_surface(slim, row))
}

/// `JumpHintBadge`: the `Kbd` (`h-5 min-w-5 rounded px-1 text-xs font-medium`, `bg-foreground/7`,
/// `text-muted-foreground`) that takes a row's right slot while `⌘` is held. Purely visual
/// (`aria-hidden`): the shortcut is `⌘1`..`⌘9`.
fn render_jump_hint(row: &RowCtx<'_>, label: &str) -> gpui_kit::AnyElement {
    let tokens = row.tokens;
    let badge = div()
        .id(("thread-jump-hint", row.row_key))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .mr(px(ROW_END_BADGE_OUTDENT_PX))
        .h(px(20.0))
        .min_w(px(20.0))
        .px(px(4.0))
        .rounded(px(4.0))
        .bg(hsla_alpha(tokens.foreground, 0.07))
        .text_size(px(META_FONT_SIZE_PX))
        .line_height(px(META_LINE_HEIGHT_PX))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(hsla(tokens.muted_foreground))
        .child(label.to_owned());
    #[cfg(test)]
    let badge = badge.test_support().a11y_group(
        SharedString::from(format!("test.sidebar.thread.{}.jump-hint", row.thread.id)),
        SharedString::from(label.to_owned()),
    );
    badge.into_any_element()
}

/// One result of the sidebar search (`SidebarSearchResultRow`).
struct SearchResultRow<'a> {
    row_key: usize,
    thread: &'a ThreadShell,
    project: ThreadProject<'a>,
    /// On the Settled shelf: a quieter favicon and title.
    settled: bool,
    /// The thread is open (`isRouteActive`).
    open: bool,
    /// The arrow keys are on it, so `Enter` opens it (`isHighlighted`).
    highlighted: bool,
    now_secs: i64,
    hover_open: bool,
    executed_model: Option<&'a str>,
    hover_rect: &'a RowRectCell,
    environment_label: Option<&'a str>,
    environment_icon: &'static str,
    catalog: &'a conn_state::providers::ModelCatalog,
    /// The message that put the thread in the results, for a thread listed for its messages.
    excerpt: Option<&'a Excerpt>,
    /// The query `excerpt` was found for, which lags the box while a search runs.
    matched_query: &'a str,
    /// Where the row is painted, to scroll the highlighted result into view.
    bounds: std::rc::Rc<std::cell::Cell<Option<gpui_kit::Bounds<gpui_kit::Pixels>>>>,
    tokens: &'a Tokens,
}

/// The slim result row Conn lists while searching (`SidebarSearchResultRow`), in the shape and
/// columns of a thread's row: a `size-4` favicon, the title (`font-medium`, `font-normal` when
/// settled), and the age (`text-xs text-muted-foreground/55`).
/// The highlighted and open results wear the active row's fill. The row is a listbox option and
/// not a tab stop (`tabIndex={-1}`): a press keeps the keyboard in the search box, as `Enter` does
/// (`onPointerDown` `preventDefault`), and the pointer moves the highlight (`onMouseMove`).
fn render_search_result_row(
    row: &SearchResultRow<'_>,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let tokens = row.tokens;
    let thread = row.thread;
    let fg = hsla(tokens.foreground);
    let sidebar_fg = hsla(tokens.sidebar_foreground);
    let secondary = hsla(tokens.sidebar_muted_foreground);
    let hover_bg = chrome::hover_fill(tokens);
    let active_bg = chrome::selected_fill(tokens);
    let lit = row.highlighted || row.open;
    let quiet = row.settled && !lit;
    let group = SharedString::from(format!("sidebar-result-{}", row.row_key));
    let regenerating = thread
        .title_regeneration
        .as_ref()
        .is_some_and(Option::is_some);

    let favicon = row.project.favicon(ROW_FAVICON_PX, tokens);
    // GPUI has no grayscale filter; `opacity-40` carries the muted look and hover restores it.
    let favicon_slot = div()
        .flex()
        .items_center()
        .flex_shrink_0()
        .when(quiet, |slot| {
            slot.opacity(0.4)
                .group_hover(group.clone(), |s| s.opacity(1.0))
        })
        .child(favicon);

    let title = div()
        .flex_1()
        .min_w_0()
        .truncate()
        .text_size(px(TITLE_FONT_SIZE_PX))
        .line_height(px(TITLE_LINE_HEIGHT_PX))
        .font_weight(if row.settled {
            gpui_kit::FontWeight::NORMAL
        } else {
            gpui_kit::FontWeight::MEDIUM
        })
        .text_color(if regenerating {
            hsla(tokens.muted_foreground)
        } else if quiet {
            hsla_alpha(tokens.sidebar_muted_foreground, 0.70)
        } else {
            fg
        })
        .when(quiet && !regenerating, |title| {
            title.group_hover(group.clone(), move |s| s.text_color(fg))
        })
        .child(thread.title.clone());

    let age = div()
        .min_w(px(ROW_END_SLOT_PX))
        .flex_shrink_0()
        .text_center()
        .text_size(px(META_FONT_SIZE_PX))
        .line_height(px(META_LINE_HEIGHT_PX))
        .text_color(hsla_alpha(tokens.muted_foreground, 0.55))
        .child(
            format_compact_relative_age_at(thread_time_timestamp(thread), row.now_secs)
                .unwrap_or_default(),
        );

    let thread_id = row.thread.id.clone();
    let hover_id = row.thread.id.clone();
    let highlight_id = row.thread.id.clone();
    let drop_id = row.thread.id.clone();
    let drop_look = DropLook::new(tokens, lit);
    let bounds = std::rc::Rc::clone(&row.bounds);
    let label = row
        .project
        .label()
        .filter(|label| !label.is_empty())
        .map_or_else(
            || thread.title.clone(),
            |label| format!("{}, {label}", thread.title),
        );
    let mut result = div()
        .id(("thread-search-result", row.row_key))
        .a11y(
            gpui_kit::Role::ListBoxOption,
            SharedString::from(format!("sidebar.search-result.{}", thread.id)),
            label,
        )
        .when(row.open, |el| el.aria_description("Open thread"))
        .aria_selected(row.highlighted)
        .group(group)
        .relative()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(ROW_MARK_GAP_PX))
        .w_full()
        .min_h(px(SLIM_ROW_HEIGHT_PX))
        .pl(px(ROW_PAD_PX))
        .pr(px(ROW_END_PAD_PX))
        .py(px(4.0))
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .cursor_pointer()
        .text_color(if lit { sidebar_fg } else { secondary })
        .on_mouse_move(cx.listener(move |app, _, _, cx| {
            app.highlight_search_result(&highlight_id, cx);
        }))
        .drag_over::<gpui_kit::ExternalPaths>(move |style, _, _, _| drop_look.apply(style))
        .on_drop(cx.listener(
            move |app, dropped: &gpui_kit::ExternalPaths, window, cx| {
                app.thread_files_dropped(&drop_id, dropped.paths().to_vec(), window, cx);
            },
        ))
        .on_hover(cx.listener(move |app, hovered: &bool, _, cx| {
            app.thread_hover_changed(&hover_id, *hovered, cx);
        }))
        // The keyboard stays in the search box: the root would take it on a press.
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|app, _, _, cx| {
                app.dismiss_thread_hover(cx);
                cx.stop_propagation();
            }),
        )
        .on_click(cx.listener(move |app, _, window, cx| {
            app.open_thread_row(&thread_id, window, cx);
        }))
        .child(favicon_slot)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(ROW_END_GAP_PX))
                        .min_w_0()
                        .child(title)
                        .child(age),
                )
                .children(
                    row.excerpt
                        .map(|excerpt| render_excerpt(excerpt, row.matched_query, tokens)),
                ),
        )
        .child(
            canvas(
                move |painted, _, _| bounds.set(Some(painted)),
                |_, _, _, _| {},
            )
            .absolute()
            .size_full(),
        );
    result = if lit {
        result.bg(active_bg).hover(move |s| s.bg(active_bg))
    } else {
        result.hover(move |s| s.bg(hover_bg).text_color(sidebar_fg))
    };
    if row.hover_open {
        result = result.child(render_thread_hover_card(
            thread,
            row.project,
            row.environment_label,
            row.environment_icon,
            row.executed_model,
            row.catalog,
            row.hover_rect,
            cx.entity().downgrade(),
            tokens,
        ));
    }
    div()
        .w_full()
        .child(result.test_support())
        .into_any_element()
}

/// `draftSurfaceClassName` rest colour: `bg-warning/4`.
fn unsent_surface(tokens: &Tokens) -> gpui_kit::Hsla {
    hsla_alpha(tokens.warning, 0.04)
}

/// `draftSurfaceClassName` hover colour: `hover:bg-warning/8`.
fn unsent_surface_hover(warning: conn_theme::Rgba) -> gpui_kit::Hsla {
    hsla_alpha(warning, 0.08)
}

/// `draftIndicator`: the `SquarePen` mark (`text-warning-foreground`) on a thread with unsent
/// input, with the `Unsent draft` label.
fn render_unsent_indicator(row: &RowCtx<'_>) -> gpui_kit::AnyElement {
    div()
        .id(("thread-unsent-draft", row.row_key))
        .test_support()
        .a11y(
            gpui_kit::Role::Image,
            SharedString::from(format!("sidebar.thread.{}.unsent-draft", row.thread.id)),
            "Unsent draft",
        )
        .flex()
        .items_center()
        .flex_shrink_0()
        .child(icons::concept(
            "superhero/edit.svg",
            12.0,
            hsla(row.tokens.warning_foreground),
        ))
        .into_any_element()
}

/// The `X` that clears a thread's unsent input: shown on row hover or keyboard focus, and
/// pressed with `Enter` / `Space` (`handleDiscardDraftClick`).
fn render_discard_thread_draft_button(
    row: &RowCtx<'_>,
    group: &SharedString,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let tokens = row.tokens;
    let muted = hsla(tokens.muted_foreground);
    let thread_id = row.thread.id.clone();
    let key_thread_id = row.thread.id.clone();
    row_end_button(("thread-discard-draft-btn", row.row_key))
        .test_support()
        .a11y_button(
            SharedString::from(format!("sidebar.thread.{}.discard-draft", row.thread.id)),
            "Discard draft",
        )
        // Not `invisible()`: a hidden element cannot take keyboard focus.
        .opacity(0.0)
        .group_hover(group.clone(), |s| s.opacity(1.0))
        .focus_visible(|s| s.opacity(1.0))
        .tab_index(0)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_key_down(cx.listener(move |app, event: &gpui_kit::KeyDownEvent, window, cx| {
            if conn_state::is_activation_key(&event.keystroke.key) {
                cx.stop_propagation();
                app.discard_thread_draft_row(&key_thread_id, window, cx);
            }
        }))
        .on_click(cx.listener(move |app, _, window, cx| {
            cx.stop_propagation();
            app.discard_thread_draft_row(&thread_id, window, cx);
        }))
        .conn_tooltip("Discard draft", tokens)
        .child(icons::concept("superhero/close.svg", 12.0, muted))
        .into_any_element()
}

/// `threadTimeTimestamp`: last user message, else last update.
fn thread_time_timestamp(thread: &ThreadShell) -> &str {
    thread
        .latest_user_message_at
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&thread.updated_at)
}

/// A project passes the sidebar's scope: no filter, an Orbit workspace that lists it, or the
/// directly filtered project.
#[must_use]
pub(crate) fn project_in_scope(
    shell: &ShellState,
    workspaces: &[OrbitWorkspace],
    active_workspace: Option<&str>,
    project_id: &str,
) -> bool {
    let Some(ws_id) = active_workspace else {
        return true;
    };
    match workspaces.iter().find(|ws| ws.id == ws_id) {
        Some(orbit_ws) => match shell.project(project_id) {
            Some(project) => workspace_matches_project(
                orbit_ws,
                &project.id,
                &project.title,
                &project.workspace_root,
            ),
            None => workspace_matches_project(orbit_ws, project_id, "", ""),
        },
        None => ws_id == project_id,
    }
}

/// Whether `thread` passes the sidebar's scope: by its Orbit Project filing when it has one
/// ([`ShellState::orbit_filing`]), else by its Conn project.
pub(crate) fn thread_in_scope(
    shell: &ShellState,
    workspaces: &[OrbitWorkspace],
    scope: Option<&str>,
    thread: &ThreadShell,
) -> bool {
    let Some(scope_id) = scope else {
        return true;
    };
    let filing = shell.orbit_filing(thread);
    let (Some(id), Some(slug)) = (filing.id(), filing.slug()) else {
        return project_in_scope(shell, workspaces, scope, &thread.project_id);
    };
    if let Some(workspace) = workspaces.iter().find(|ws| ws.id == scope_id) {
        return workspace.project_keys.iter().any(|key| key == slug);
    }
    conn_state::orbit_filing_id(scope_id) == Some(id)
}

pub(crate) fn older_project_scope(
    shell: &ShellState,
    workspaces: &[OrbitWorkspace],
    scope: Option<&str>,
) -> Option<HashSet<String>> {
    let selected = scope?;
    let mut keys: HashSet<String> = shell
        .projects
        .iter()
        .filter(|p| project_in_scope(shell, workspaces, scope, &p.id))
        .map(|p| p.id.clone())
        .collect();
    if conn_state::orbit_filing_id(selected).is_some() {
        keys.insert(selected.to_owned());
    } else if let Some(workspace) = workspaces.iter().find(|ws| ws.id == selected) {
        // Orbit Projects the workspace lists that hold filings, older settled ones included.
        keys.extend(
            shell
                .hub_filings()
                .into_iter()
                .flat_map(conn_state::HubFilings::filed_projects)
                .filter(|p| workspace.project_keys.contains(&p.slug))
                .map(|p| conn_state::orbit_filing_key(p.id)),
        );
    }
    Some(keys)
}

/// Active thread ids in sidebar order: pinned (`pinOrderKey`) first, then those that own Orbit
/// tasks, then the other active ones (both `activeOrderKey`).
#[must_use]
pub(crate) fn ordered_active_thread_ids(shell: &ShellState) -> Vec<String> {
    let (mut pinned, mut active): (Vec<&ThreadShell>, Vec<&ThreadShell>) = shell
        .top_level_active_threads()
        .partition(|t| t.pinned_at.as_ref().is_some_and(Option::is_some));
    sort_pinned(&mut pinned);
    sort_active(&mut active);
    let (tasks, active) = split_tasks(active);
    pinned
        .into_iter()
        .chain(tasks)
        .chain(active)
        .map(|t| t.id.clone())
        .collect()
}

/// Splits unpinned active threads into those that own Orbit tasks and the rest, each in the order
/// it had.
fn split_tasks(active: Vec<&ThreadShell>) -> (Vec<&ThreadShell>, Vec<&ThreadShell>) {
    active
        .into_iter()
        .partition(|thread| has_orbit_tasks(thread))
}

/// Current Unix time in seconds.
pub(crate) fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Formats an ISO-8601 timestamp relative to `now_secs` (Unix epoch seconds)
/// matching Conn's `compactSidebarTimeLabel(formatRelativeTimeLabel(...))`:
/// `< 60s` -> `"now"`, `< 60m` -> `"5m"`, `< 24h` -> `"3h"`, `>= 24h` -> `"2d"` / `"247d"`.
#[must_use]
pub(crate) fn format_compact_relative_age_at(iso: &str, now_secs: i64) -> Option<String> {
    let ts_secs = parse_iso8601_unix_secs(iso)?;
    let elapsed_secs = (now_secs - ts_secs).max(0);
    if elapsed_secs < 60 {
        return Some("now".to_owned());
    }
    let minutes = elapsed_secs / 60;
    if minutes < 60 {
        return Some(format!("{minutes}m"));
    }
    let hours = minutes / 60;
    if hours < 24 {
        return Some(format!("{hours}h"));
    }
    let days = hours / 24;
    Some(format!("{days}d"))
}

/// Parses an RFC 3339 / ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|±HH:MM)`)
/// into Unix epoch seconds.
pub(crate) fn parse_iso8601_unix_secs(iso: &str) -> Option<i64> {
    let s = iso.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut rest = s.get(19..)?;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        rest = after_dot.get(digits..)?;
    }

    let tz_offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else if rest.len() == 6
        && (rest.starts_with('+') || rest.starts_with('-'))
        && rest.as_bytes()[3] == b':'
    {
        let sign: i64 = if rest.starts_with('+') { 1 } else { -1 };
        let tz_h: i64 = rest.get(1..3)?.parse().ok()?;
        let tz_m: i64 = rest.get(4..6)?.parse().ok()?;
        if !(0..=23).contains(&tz_h) || !(0..=59).contains(&tz_m) {
            return None;
        }
        sign * (tz_h * 3600 + tz_m * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - tz_offset_secs)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The threads the sidebar lists for `query`, each group in display order.
pub(crate) struct SidebarLists<'a> {
    pub(crate) pinned: Vec<&'a ThreadShell>,
    /// The threads that own an Orbit task and are neither pinned nor settled.
    pub(crate) tasks: Vec<&'a ThreadShell>,
    pub(crate) active: Vec<&'a ThreadShell>,
    /// Every settled thread the client holds, whether the shelf lists it or not, newest settle
    /// first.
    pub(crate) settled: Vec<&'a ThreadShell>,
    /// The settled threads the shelf may list: those at or above its frontier.
    pub(crate) listed_settled: Vec<&'a ThreadShell>,
    /// Threads listed only because a message matches the search, in the order it ranked them.
    pub(crate) messages: Vec<&'a ThreadShell>,
}

/// A drop the server has not caught up with, and the thread as the drop leaves it.
pub(crate) type PendingDropRef<'a> = Option<(&'a OptimisticDrop, &'a ThreadShell)>;

/// The pinned, task-owning, active and settled threads of the open scope that match `query` (every
/// thread for an empty one), with a drop in flight held where it landed
/// (`partitionSidebarThreads`).
/// One place decides it, for the list, the search results and traversal.
#[must_use]
pub(crate) fn sidebar_lists<'a>(
    shell: &'a ShellState,
    workspaces: &[OrbitWorkspace],
    active_workspace: Option<&str>,
    query: &str,
    message_order: &[String],
    pending: PendingDropRef<'a>,
) -> SidebarLists<'a> {
    let in_scope =
        |thread: &&ThreadShell| thread_in_scope(shell, workspaces, active_workspace, thread);
    let title_match = |thread: &&ThreadShell| {
        thread_matches_search(
            thread,
            ThreadProject::of(
                shell,
                thread,
                shell.project_for_thread(&thread.id, &thread.project_id),
            ),
            query,
        )
    };
    let held_out = pending.map(|(drop, _)| drop.id.as_str());
    // `filterSidebarV2VisibleThreads`: an archived thread is on no list of the sidebar, the
    // Settled shelf included (the Archived page that lists them is dropped, `docs/scope.md` #9).
    let kept = |thread: &&ThreadShell| {
        Some(thread.id.as_str()) != held_out
            && thread.archived_at.as_deref().is_none_or(str::is_empty)
    };
    let (mut pinned, mut active): (Vec<&ThreadShell>, Vec<&ThreadShell>) = shell
        .top_level_active_threads()
        .filter(kept)
        .partition(|t| t.pinned_at.as_ref().is_some_and(Option::is_some));
    let mut settled: Vec<&ThreadShell> = shell
        .all_settled_threads()
        .into_iter()
        .filter(kept)
        .collect();
    // The listed rows are the held ones at or above the frontier, in the same order: no second
    // sort of every settled thread (`top_level_settled_threads`).
    let mut listed_settled: Vec<&ThreadShell> = settled
        .iter()
        .copied()
        .filter(|thread| shell.is_listed_settled(thread))
        .collect();
    if let Some((drop, thread)) = pending {
        match drop.section {
            Section::Pinned => pinned.push(thread),
            Section::Active => active.push(thread),
            // It settles now, so it is the newest.
            Section::Settled => {
                settled.insert(0, thread);
                listed_settled.insert(0, thread);
            }
        }
    }
    sort_pinned(&mut pinned);
    sort_active(&mut active);
    if let Some((drop, _)) = pending
        && let Some(order) = &drop.order
    {
        let list = match drop.section {
            Section::Pinned => Some(&mut pinned),
            Section::Active => Some(&mut active),
            Section::Settled => None,
        };
        if let Some(list) = list {
            let ids: Vec<String> = list.iter().map(|t| t.id.clone()).collect();
            let by_id: HashMap<&str, &ThreadShell> =
                list.iter().map(|t| (t.id.as_str(), *t)).collect();
            let ordered: Vec<&ThreadShell> = order_by_preferred(&ids, order)
                .iter()
                .filter_map(|id| by_id.get(id.as_str()).copied())
                .collect();
            *list = ordered;
        }
    }
    let scoped = |list: &mut Vec<&ThreadShell>| list.retain(|t| in_scope(t) && title_match(t));
    scoped(&mut pinned);
    scoped(&mut active);
    scoped(&mut settled);
    scoped(&mut listed_settled);
    // Threads a message matches, past those the title already lists.
    let messages = if message_order.is_empty() {
        Vec::new()
    } else {
        let listed: HashSet<&str> = pinned
            .iter()
            .chain(&active)
            .chain(&settled)
            .map(|t| t.id.as_str())
            .collect();
        let candidates: HashMap<&str, &ThreadShell> = shell
            .top_level_active_threads()
            .chain(shell.all_settled_threads())
            .filter(|t| in_scope(t))
            .map(|t| (t.id.as_str(), t))
            .collect();
        message_order
            .iter()
            .filter(|id| !listed.contains(id.as_str()))
            .filter_map(|id| candidates.get(id.as_str()).copied())
            .collect()
    };
    let (tasks, active) = split_tasks(active);
    SidebarLists {
        pinned,
        tasks,
        active,
        settled,
        listed_settled,
        messages,
    }
}

/// The Settled shelf as drawn for `lists`: its rows, the count in its header and what is left to
/// show (`visibleSettledThreads`, `sidebarSettledCount`).
#[must_use]
pub(crate) fn shelf_of(
    lists: &SidebarLists<'_>,
    shell: &ShellState,
    workspaces: &[OrbitWorkspace],
    active_workspace: Option<&str>,
    open: Option<&str>,
    expanded: bool,
    visible_count: usize,
) -> ShelfView {
    let ids = |threads: &[&ThreadShell]| -> Vec<String> {
        threads.iter().map(|t| t.id.clone()).collect()
    };
    let scope = older_project_scope(shell, workspaces, active_workspace);
    shelf_view(&ShelfInput {
        listed: &ids(&lists.listed_settled),
        held: &ids(&lists.settled),
        unloaded: shell.unloaded_older_settled(scope.as_ref()),
        more_pages: shell.older_filing_pages_remain(scope.as_ref()),
        open,
        expanded,
        visible_count,
    })
}

/// [`shelf_of`] for the lists the scope holds with no search.
#[must_use]
pub(crate) fn settled_shelf(
    shell: &ShellState,
    workspaces: &[OrbitWorkspace],
    active_workspace: Option<&str>,
    pending: PendingDropRef<'_>,
    open: Option<&str>,
    expanded: bool,
    visible_count: usize,
) -> ShelfView {
    let lists = sidebar_lists(shell, workspaces, active_workspace, "", &[], pending);
    shelf_of(
        &lists,
        shell,
        workspaces,
        active_workspace,
        open,
        expanded,
        visible_count,
    )
}

/// Matches a thread against the sidebar search query: every whitespace-separated term must appear
/// case-insensitively in the thread title, project title, or branch name.
#[must_use]
fn thread_matches_search(thread: &ThreadShell, project: ThreadProject<'_>, query: &str) -> bool {
    thread_fields_match_search(
        &thread.title,
        project.label(),
        thread.branch.as_deref(),
        query,
    )
}

#[must_use]
fn thread_fields_match_search(
    title: &str,
    project_title: Option<&str>,
    branch: Option<&str>,
    query: &str,
) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return true;
    }
    let title = title.to_ascii_lowercase();
    let project_title = project_title
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let branch = branch.map(str::to_ascii_lowercase).unwrap_or_default();
    trimmed.split_whitespace().all(|term| {
        let needle = term.to_ascii_lowercase();
        title.contains(&needle) || project_title.contains(&needle) || branch.contains(&needle)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The least free room between Hide sidebar and the trailing group at the minimum width.
    const SIDEBAR_HEADER_MIN_CLEARANCE_PX: f32 = 20.0;

    #[test]
    fn the_minimum_sidebar_width_fits_every_header_control_at_full_size() {
        // Traffic lights, Hide sidebar, then the update button, its gap and Settings.
        let controls = SIDEBAR_TOGGLE_LEFT_OFFSET_PX
            + HEADER_ICON_BTN_PX
            + HEADER_ICON_BTN_PX
            + HEADER_TRAILING_GAP_PX
            + HEADER_ICON_BTN_PX
            + SIDEBAR_HEADER_RIGHT_INSET_PX;
        assert_eq!(controls, 188.0, "the header's control budget");
        assert!(
            controls + SIDEBAR_HEADER_MIN_CLEARANCE_PX <= conn_state::SIDEBAR_MIN_WIDTH,
            "{} px minimum sidebar must fit {controls} px of 28 px controls plus {} px clearance",
            conn_state::SIDEBAR_MIN_WIDTH,
            SIDEBAR_HEADER_MIN_CLEARANCE_PX,
        );
    }

    #[test]
    fn thread_search_matches_title_project_and_branch() {
        let title = "Fix macOS vibrancy shell color";
        let project = Some("conn-gpui");
        let branch = Some("feat/vibrancy-fix");

        assert!(
            thread_fields_match_search(title, project, branch, ""),
            "empty query matches all threads"
        );
        assert!(
            thread_fields_match_search(title, project, branch, "vibrancy"),
            "matches thread title case-insensitively"
        );
        assert!(
            thread_fields_match_search(title, project, branch, "gpui VIBRANCY"),
            "multi-term query matches across project title and thread title"
        );
        assert!(
            thread_fields_match_search(title, project, branch, "feat/vibrancy"),
            "matches branch name"
        );
        assert!(
            !thread_fields_match_search(title, project, branch, "vibrancy missing"),
            "rejects when any term does not match"
        );
    }

    #[test]
    fn relative_age_formats_seconds_minutes_hours_days() {
        let now = parse_iso8601_unix_secs("2026-11-21T12:00:00.000Z").expect("valid reference");

        assert_eq!(
            format_compact_relative_age_at("2026-11-21T11:59:30.000Z", now).as_deref(),
            Some("now")
        );
        assert_eq!(
            format_compact_relative_age_at("2026-11-21T12:05:00.000Z", now).as_deref(),
            Some("now")
        );
        assert_eq!(
            format_compact_relative_age_at("2026-11-21T11:55:00.000Z", now).as_deref(),
            Some("5m")
        );
        assert_eq!(
            format_compact_relative_age_at("2026-11-21T09:00:00.000Z", now).as_deref(),
            Some("3h")
        );
        assert_eq!(
            format_compact_relative_age_at("2026-11-19T12:00:00.000Z", now).as_deref(),
            Some("2d")
        );
        assert_eq!(
            format_compact_relative_age_at("2026-03-19T12:00:00.000Z", now).as_deref(),
            Some("247d")
        );
    }

    #[test]
    fn middle_truncate_keeps_prefix_and_suffix() {
        assert_eq!(middle_truncate("main", 10), "main");
        let out = middle_truncate("feat/wave1-sidebar-context-header", 15);
        assert_eq!(out.chars().count(), 15);
        assert!(out.starts_with("feat/wa"));
        assert!(out.ends_with("header"));
        assert!(out.contains('…'));
    }

    #[test]
    fn an_archived_thread_is_on_no_list_of_the_sidebar() {
        let mut shell = crate::fixture::demo_shell_state();
        let mut archived = shell
            .top_level_active_threads()
            .next()
            .expect("an active thread")
            .clone();
        archived.id = "archived-thread".to_owned();
        archived.archived_at = Some("2026-11-20T10:00:00.000Z".to_owned());
        shell.archived_threads.push(archived);
        let lists = sidebar_lists(&shell, &[], None, "", &[], None);
        let listed = |threads: &[&ThreadShell]| threads.iter().any(|t| t.id == "archived-thread");
        assert!(!listed(&lists.pinned));
        assert!(!listed(&lists.active));
        assert!(!listed(&lists.settled));
        assert!(!listed(&lists.listed_settled));
        assert!(
            shell.find_thread("archived-thread").is_some(),
            "the shell still holds it, so a link to it opens"
        );
    }

    /// The demo shell with an Orbit task on each of its first three active threads, the first of
    /// them pinned and the second settled, and the ids of the three.
    fn shell_with_task_owners() -> (ShellState, [String; 3]) {
        let mut shell = crate::fixture::demo_shell_state();
        let ids: Vec<String> = shell
            .top_level_active_threads()
            .map(|t| t.id.clone())
            .collect();
        assert!(
            ids.len() > 3,
            "the demo shell also has a thread with no task"
        );
        let owners = [ids[0].clone(), ids[1].clone(), ids[2].clone()];
        for thread in &mut shell.threads {
            if owners.contains(&thread.id) {
                thread.orbit_tasks = Some(vec![crate::fixture::orbit_task("implementing")]);
            }
            if thread.id == owners[0] {
                thread.pinned_at = Some(Some("2026-11-22T12:00:00.000Z".to_owned()));
            }
            if thread.id == owners[1] {
                sidebar_drag::apply_drop(
                    thread,
                    Section::Settled,
                    "2026-11-22T12:00:00.000Z",
                    None,
                );
            }
        }
        (shell, owners)
    }

    #[test]
    fn a_thread_with_an_orbit_task_is_settled_then_pinned_then_in_tasks() {
        let (shell, [pinned, settled, owner]) = shell_with_task_owners();
        let lists = sidebar_lists(&shell, &[], None, "", &[], None);
        let ids = |threads: &[&ThreadShell]| -> Vec<String> {
            threads.iter().map(|t| t.id.clone()).collect()
        };
        assert_eq!(ids(&lists.pinned), [pinned.as_str()]);
        assert_eq!(ids(&lists.tasks), [owner.as_str()]);
        assert!(lists.settled.iter().any(|t| t.id == settled));
        assert!(!lists.active.is_empty());
        assert!(
            !lists.active.iter().any(|t| has_orbit_tasks(t)),
            "no task owner stays among the active threads"
        );

        let order = ordered_active_thread_ids(&shell);
        assert_eq!(order[..2], [pinned, owner]);
        assert_eq!(order[2..], ids(&lists.active));
    }

    #[test]
    fn no_thread_is_in_tasks_without_an_orbit_task() {
        let mut shell = crate::fixture::demo_shell_state();
        for thread in &mut shell.threads {
            thread.orbit_tasks = Some(Vec::new());
        }
        let lists = sidebar_lists(&shell, &[], None, "", &[], None);
        assert!(lists.tasks.is_empty());
        assert!(!lists.active.is_empty());
    }

    #[test]
    fn a_drop_in_flight_holds_the_thread_where_it_landed_in_every_list() {
        let shell = crate::fixture::demo_shell_state();
        let held = shell
            .top_level_active_threads()
            .next()
            .expect("an active thread")
            .clone();
        let plain = sidebar_lists(&shell, &[], None, "", &[], None);
        assert!(plain.active.iter().any(|t| t.id == held.id));

        let mut settled = held.clone();
        sidebar_drag::apply_drop(
            &mut settled,
            Section::Settled,
            "2026-11-23T10:00:00.000Z",
            None,
        );
        let drop = OptimisticDrop::new(
            &sidebar_drag::DropPlan::Settle,
            &held.id,
            Section::Active,
            Section::Settled,
            "2026-11-23T10:00:00.000Z",
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("a settle is a drop");
        let lists = sidebar_lists(&shell, &[], None, "", &[], Some((&drop, &settled)));
        assert!(!lists.active.iter().any(|t| t.id == held.id));
        assert_eq!(
            lists.settled.first().map(|t| t.id.as_str()),
            Some(held.id.as_str()),
            "it is the newest settled thread"
        );
        assert_eq!(
            lists.listed_settled.first().map(|t| t.id.as_str()),
            Some(held.id.as_str())
        );
        let shelf = shelf_of(&lists, &shell, &[], None, None, true, 10);
        assert_eq!(shelf.rows.first(), Some(&held.id));
    }

    #[test]
    fn threads_a_message_matches_follow_the_title_matches_and_leave_out_those_already_listed() {
        let shell = crate::fixture::demo_shell_state();
        let mut threads = shell.top_level_active_threads();
        let by_title = threads.next().expect("a thread").clone();
        let by_message = threads.next().expect("another thread").clone();
        let order = vec![by_message.id.clone(), by_title.id.clone()];
        let lists = sidebar_lists(&shell, &[], None, &by_title.title, &order, None);
        assert!(lists.active.iter().any(|t| t.id == by_title.id));
        assert_eq!(
            lists
                .messages
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            [by_message.id.as_str()],
            "the title match is not listed twice, and the message match follows"
        );
    }

    #[test]
    fn relative_age_handles_timezone_offsets_and_invalid_input() {
        let now = parse_iso8601_unix_secs("2026-11-21T12:00:00Z").expect("valid reference");
        // 13:00+02:00 == 11:00Z -> 1h ago
        assert_eq!(
            format_compact_relative_age_at("2026-11-21T13:00:00+02:00", now).as_deref(),
            Some("1h")
        );
        assert_eq!(format_compact_relative_age_at("not-a-timestamp", now), None);
        assert_eq!(format_compact_relative_age_at("", now), None);
    }
}
