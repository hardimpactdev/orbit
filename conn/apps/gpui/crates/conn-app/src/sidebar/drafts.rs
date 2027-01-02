//! Unsent new-thread drafts in the thread sidebar (`SidebarDraftBlock.tsx`). Which drafts get a
//! row, their order and their label come from `conn_state::sidebar`; this file draws them.
//!
//! A row shows the draft's project (favicon, name, pen) above the first line of its prompt.
//! Click reopens the draft, `x` discards it, right-click opens its menu.

use std::collections::HashSet;

use conn_state::{
    DiscardNotice, ProjectShell, SidebarDraftRow, TreeRow, draft_row_label, draft_tree_key,
    is_activation_key, notice_short_summary, notice_summary, undo_button_label, undo_label,
};
use conn_theme::{Appearance, Tokens};
use gpui_kit::TestSupportExt as _;
use gpui_kit::{
    Context, FocusHandle, InteractiveElement as _, IntoElement as _, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, canvas, div,
    px,
};

use crate::a11y::ConnA11yExt as _;
use crate::app::ConnMacApp;
use crate::icons;
use crate::panels::chrome::{self, ConnTooltipExt as _};
use crate::sidebar::thread_list::{
    LIST_INSET_PX, ROW_END_GAP_PX, ROW_END_PAD_PX, ROW_MARK_GAP_PX, ROW_PAD_PX, ROW_TITLE_PX,
    row_end_button, row_end_controls,
};
use crate::sidebar::tree::{RowFocus, SidebarTree, focus_ring};
use crate::sidebar::{render_project_favicon, render_project_monogram};
use crate::theme::{hsla, hsla_alpha};

/// `h-[4.875rem]` row height.
const DRAFT_ROW_HEIGHT_PX: f32 = 78.0;
const ROW_INSET_Y_PX: f32 = 8.0;
const FAVICON_PX: f32 = 16.0;
/// `text-xs` project name, `text-sm` preview.
const PROJECT_FONT_PX: f32 = 12.0;
const PREVIEW_FONT_PX: f32 = 14.0;
const PREVIEW_LINE_PX: f32 = 20.0;

/// What the sidebar shows for drafts.
pub(crate) struct DraftSidebar<'a> {
    pub(crate) rows: Vec<DraftRowView<'a>>,
    /// The notice for a discard or a settle that can still be brought back.
    pub(crate) undo: Option<UndoNotice>,
    /// The notice's `Undo` button.
    pub(crate) undo_focus: &'a FocusHandle,
    /// Started threads whose composer holds unsent input (their rows carry the pen mark).
    pub(crate) unsent_threads: HashSet<String>,
}

/// What the undo notice at the foot of the sidebar says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UndoNotice {
    /// Discards or settles that `⌘Z` or the button bring back.
    Undoable(DiscardNotice),
    /// An undo that could not bring the thread or input back.
    Failed(&'static str),
}

/// One draft row with the project it targets.
pub(crate) struct DraftRowView<'a> {
    pub(crate) row: &'a SidebarDraftRow,
    pub(crate) project: Option<&'a ProjectShell>,
}

/// One row per draft.
#[must_use]
pub(crate) fn render_draft_rows(
    rows: &[DraftRowView<'_>],
    tree: &mut SidebarTree,
    tokens: &Tokens,
    cx: &mut Context<'_, ConnMacApp>,
) -> Vec<gpui_kit::AnyElement> {
    rows.iter()
        .map(|view| {
            let focus = tree.row(TreeRow::leaf(draft_tree_key(&view.row.draft_id)), cx);
            render_draft_row(view, &focus, tokens, cx).into_any_element()
        })
        .collect()
}

fn render_draft_row(
    view: &DraftRowView<'_>,
    focus: &RowFocus,
    tokens: &Tokens,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::Div {
    let row = view.row;
    let muted = hsla(tokens.sidebar_muted_foreground);
    let fg = hsla(tokens.foreground);
    let hover_bg = hsla_alpha(tokens.warning, 0.08);
    let button_hover = chrome::hover_fill(tokens);
    let project_name = view.project.map_or("", |p| p.title.as_str());
    let favicon = view.project.map_or_else(
        || render_project_monogram("New", FAVICON_PX, tokens),
        |p| render_project_favicon(p, FAVICON_PX, tokens),
    );
    let group = SharedString::from(format!("sidebar-draft-group-{}", row.draft_id));

    let discard_id = row.draft_id.clone();
    let discard_key_id = row.draft_id.clone();
    let discard = row_end_button(SharedString::from(format!(
        "sidebar-draft-discard-{}",
        row.draft_id
    )))
        .test_support()
        .a11y_button(
            format!("sidebar.draft.discard.{}", row.draft_id),
            "Discard draft",
        )
        // Not `invisible()`: a hidden element cannot take keyboard focus, and the button shows
        // on row hover or keyboard focus (`has-[:focus-visible]`).
        .opacity(0.0)
        .group_hover(group.clone(), |s| s.opacity(1.0))
        .focus_visible(|s| s.opacity(1.0))
        .tab_index(0)
        .hover(move |s| s.bg(button_hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_key_down(cx.listener(move |app, event: &gpui_kit::KeyDownEvent, window, cx| {
            // Keys on the button belong to the button, not to the row around it.
            if is_activation_key(&event.keystroke.key) {
                cx.stop_propagation();
                app.discard_draft_row(&discard_key_id, window, cx);
            }
        }))
        .on_click(cx.listener(move |app, _, window, cx| {
            cx.stop_propagation();
            app.discard_draft_row(&discard_id, window, cx);
        }))
        .conn_tooltip("Discard draft", tokens)
        .child(icons::concept("superhero/close.svg", 12.0, muted));

    let open_id = row.draft_id.clone();
    let key = draft_tree_key(&row.draft_id);
    let menu_id = row.draft_id.clone();
    // Where the row was last painted, for a menu opened from the keyboard.
    let measured = std::rc::Rc::clone(&focus.bounds);
    let ring = focus_ring(tokens);
    // The row's line takes room in GPUI; what is in the row keeps its place.
    let outlined = tokens.appearance == Appearance::Light && !row.active;
    let line = if outlined { 1.0 } else { 0.0 };
    let mut card = div()
        .id(SharedString::from(format!(
            "sidebar-draft-row-{}",
            row.draft_id
        )))
        .a11y(
            gpui_kit::Role::ListItem,
            format!("sidebar.draft.{}", row.draft_id),
            draft_row_label(&row.preview, view.project.map(|p| p.title.as_str())),
        )
        .aria_selected(row.active)
        .group(group)
        .relative()
        // `role="button" tabIndex={0}` with `focus-visible:ring-2 ring-inset`; the tree's keys
        // move between rows, `Enter` / `Space` reopen the draft, the menu keys open its menu.
        .track_focus(&focus.handle)
        .focus_visible(move |s| s.shadow(vec![ring]))
        .on_key_down(cx.listener(move |app, event: &gpui_kit::KeyDownEvent, window, cx| {
            app.sidebar_row_key(&key, event, window, cx);
        }))
        .flex()
        .flex_col()
        .w_full()
        .h(px(DRAFT_ROW_HEIGHT_PX))
        .pl(px(ROW_PAD_PX - line))
        .pr(px(ROW_END_PAD_PX - line))
        .pt(px(ROW_INSET_Y_PX - 1.0))
        .pb(px(ROW_INSET_Y_PX - line))
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .border_t_1()
        .cursor_pointer()
        .on_click(cx.listener(move |app, _, window, cx| {
            app.open_draft(&open_id, Some(window), cx);
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |app, event: &gpui_kit::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                app.open_draft_menu(menu_id.clone(), event.position, cx);
            }),
        );
    card = if row.active {
        card.bg(chrome::selected_fill(tokens))
            .border_color(hsla_alpha(tokens.shell_divider_raised, 0.50))
    } else {
        card.bg(hsla_alpha(tokens.warning, 0.04))
            .border_color(gpui_kit::transparent_black())
            .hover(move |s| s.bg(hover_bg))
    };
    if outlined {
        card = card
            .border_1()
            .border_color(hsla_alpha(tokens.sidebar_border, 0.70));
    }

    let top = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(ROW_END_GAP_PX))
        .w_full()
        .h(px(20.0))
        .flex_none()
        .min_w_0()
        .child(favicon.mr(px(ROW_MARK_GAP_PX - ROW_END_GAP_PX)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(PROJECT_FONT_PX))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(muted)
                .child(project_name.to_owned()),
        )
        .child(icons::concept(
            "superhero/edit.svg",
            12.0,
            hsla(tokens.warning_foreground),
        ))
        .child(row_end_controls([discard.into_any_element()]));
    let preview = div()
        .mt(px(2.0))
        // Under the project's name. The row has room for two lines.
        .pl(px(ROW_TITLE_PX - ROW_PAD_PX))
        .flex_none()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .text_ellipsis()
        .line_clamp(2)
        .text_size(px(PREVIEW_FONT_PX))
        .line_height(px(PREVIEW_LINE_PX))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(fg.opacity(0.9))
        .child(row.preview.clone());

    div().w_full().flex_none().child(
        card.child(top)
            .child(preview)
            .child(
                canvas(
                    move |bounds, _, _| measured.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .test_support(),
    )
}

/// The undo notice (`SidebarThreadUndoNotice`): `Discarded,` or `Settled,` with a `⌘Z to undo`
/// button, at the foot of the sidebar card. After an undo that failed it says why instead.
#[must_use]
pub(crate) fn render_draft_undo_notice(
    notice: UndoNotice,
    focus: &FocusHandle,
    tokens: &Tokens,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let muted = hsla(tokens.sidebar_muted_foreground);
    let fg = hsla(tokens.foreground);
    let hover_bg = hsla(tokens.sidebar_row_hover);
    let ring = focus_ring(tokens);
    let (summary, spoken) = match notice {
        UndoNotice::Undoable(undoable) => (
            notice_short_summary(undoable),
            format!("{}, {}", notice_summary(undoable), undo_label()),
        ),
        UndoNotice::Failed(reason) => (reason.to_owned(), reason.to_owned()),
    };
    let row = div()
        .id("sidebar-draft-undo-notice")
        .test_support()
        .a11y_group("sidebar.draft-undo", spoken)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .flex_shrink_0()
        .mx(px(LIST_INSET_PX))
        .mb(px(LIST_INSET_PX))
        .px(px(ROW_PAD_PX))
        .h(px(36.0))
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
        .border_1()
        .border_color(hsla_alpha(tokens.sidebar_border, 0.70))
        .text_size(px(PROJECT_FONT_PX))
        .text_color(muted)
        .child(div().flex_1().min_w_0().truncate().child(summary));
    let UndoNotice::Undoable(undoable) = notice else {
        return row.into_any_element();
    };
    row.child(
        div()
            .id("sidebar-draft-undo")
            .test_support()
            .a11y_button(
                "sidebar.draft-undo.button",
                undo_button_label(undoable.action),
            )
            .track_focus(focus)
            .focus_visible(move |s| s.shadow(vec![ring]))
            .on_key_down(cx.listener(|app, event: &gpui_kit::KeyDownEvent, _, cx| {
                if is_activation_key(&event.keystroke.key) {
                    cx.stop_propagation();
                    app.undo_latest_action(cx);
                }
            }))
            .flex_shrink_0()
            .px(px(6.0))
            .py(px(2.0))
            .rounded(px(4.0))
            .cursor_pointer()
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(fg)
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|app, _, _, cx| app.undo_latest_action(cx)))
            .child(undo_label()),
    )
    .into_any_element()
}
