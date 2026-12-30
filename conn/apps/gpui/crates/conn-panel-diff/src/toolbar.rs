//! The Diff panel's docked bar: what is compared in one container (the scope and, for a branch,
//! its base and head), the totals as plain text, and the actions in a container at the end. Its two
//! menus open by pointer or keyboard; the focus stays on the trigger while one is open.

use conn_ui::a11y::{ConnA11yExt as _, ListRowIds};
use conn_ui::chrome::{self, BarButtonState, ConnTooltipExt as _, FloatingSurfaceExt as _};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, BoxShadow, ClickEvent, Context, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    Role, ScrollHandle, SharedString, Toggled, Window, anchored, deferred, div, px,
};

use crate::{
    DiffLoadState, DiffPanel, DiffScope, DiffViewMode, UI_LINE_HEIGHT_PX, UI_TEXT_PX, muted_text,
};

/// A panel narrower than this leaves out the number of files.
const FILE_COUNT_MIN_WIDTH_PX: f32 = 560.0;
/// A panel narrower than this also leaves out the number of lines, and caps the file list.
const TOTALS_MIN_WIDTH_PX: f32 = 440.0;
/// The base and head keep at least this much, shortened.
const BASE_REF_MIN_WIDTH_PX: f32 = 48.0;
/// What stays of a long head beside a long base.
const HEAD_REF_MIN_WIDTH_PX: f32 = 28.0;
const MENU_WIDTH_PX: f32 = 264.0;
const MENU_MAX_HEIGHT_PX: f32 = 320.0;
/// From a menu to the panel's edge, which is the window's less the shell inset.
const MENU_EDGE_PX: f32 = 8.0;
/// Commits the scope menu lists.
const MENU_COMMITS: usize = 12;

/// What the panel leaves out for want of width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelFit {
    Full,
    NoFileCount,
    Narrow,
}

impl PanelFit {
    /// Before its first layout (`None`) the panel shows everything.
    pub(crate) fn of(width: Option<f32>) -> Self {
        match width {
            Some(width) if width < TOTALS_MIN_WIDTH_PX => Self::Narrow,
            Some(width) if width < FILE_COUNT_MIN_WIDTH_PX => Self::NoFileCount,
            _ => Self::Full,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolbarMenu {
    Scope,
    BaseRef,
}

/// What a menu row chooses. It names the row under the keyboard too, so rows that load while the
/// menu is open never move the highlight to another choice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MenuTarget {
    Scope(DiffScope),
    /// `None` compares with the automatic base.
    BaseRef(Option<String>),
}

#[derive(Debug)]
struct MenuChoice {
    id: SharedString,
    ax_id: SharedString,
    ax_label: SharedString,
    label: SharedString,
    icon: Option<&'static str>,
    hint: Option<SharedString>,
    selected: bool,
    target: MenuTarget,
}

#[derive(Debug)]
enum MenuEntry {
    Separator,
    Heading(&'static str),
    Choice(MenuChoice),
}

impl MenuEntry {
    fn choice(&self) -> Option<&MenuChoice> {
        match self {
            Self::Choice(choice) => Some(choice),
            _ => None,
        }
    }
}

/// One action of the bar's last container.
struct Action {
    id: &'static str,
    ax_id: &'static str,
    label: &'static str,
    tooltip: &'static str,
    icon: &'static str,
    /// Whether a setting is on; `None` for an action that is no setting.
    pressed: Option<bool>,
    run: fn(&mut DiffPanel, &mut Context<'_, DiffPanel>),
}

impl DiffPanel {
    pub(crate) fn close_menu(&mut self) {
        self.menu = None;
        self.menu_focus = None;
        self.menu_highlight = None;
    }

    /// Closes a menu the keyboard opened once the focus has left its trigger.
    pub(crate) fn close_menu_without_focus(&mut self, window: &Window) {
        if let Some(focus) = &self.menu_focus
            && !focus.is_focused(window)
        {
            self.close_menu();
        }
    }

    fn has_git(&self) -> bool {
        self.workspace_root.is_some() && self.pull_request.is_none()
    }

    fn has_turns(&self) -> bool {
        !self.available_turns.is_empty() && self.pull_request.is_none()
    }

    /// `focus` is the trigger's when the keyboard opens the menu, which then highlights a row.
    fn open_menu(
        &mut self,
        menu: ToolbarMenu,
        focus: Option<FocusHandle>,
        cx: &mut Context<'_, Self>,
    ) {
        let by_keyboard = focus.is_some();
        self.menu = Some(menu);
        self.menu_focus = focus;
        self.menu_highlight = None;
        self.menu_scroll = ScrollHandle::new();
        if menu == ToolbarMenu::BaseRef {
            self.load_refs_if_needed(cx);
        }
        if by_keyboard {
            let entries = self.menu_entries(menu);
            let start = entries
                .iter()
                .position(|entry| entry.choice().is_some_and(|choice| choice.selected))
                .or_else(|| entries.iter().position(|entry| entry.choice().is_some()));
            self.highlight_entry(&entries, start);
        }
        cx.notify();
    }

    fn highlight_entry(&mut self, entries: &[MenuEntry], index: Option<usize>) {
        let Some((index, choice)) =
            index.and_then(|index| Some((index, entries.get(index)?.choice()?)))
        else {
            return;
        };
        self.menu_highlight = Some(choice.target.clone());
        self.menu_scroll.scroll_to_item(index);
    }

    fn choose(&mut self, target: MenuTarget, cx: &mut Context<'_, Self>) {
        self.close_menu();
        let changed = match target {
            MenuTarget::Scope(scope) => {
                let changed = self.scope != scope;
                self.scope = scope;
                changed
            }
            MenuTarget::BaseRef(base_ref) => {
                let changed = self.base_ref != base_ref;
                self.base_ref = base_ref;
                changed
            }
        };
        if changed {
            self.reload(cx);
        } else {
            cx.notify();
        }
    }

    /// A press on a trigger, or Enter or Space while it has the focus: with a row highlighted in
    /// its open menu the key takes that row.
    fn press_trigger(
        &mut self,
        menu: ToolbarMenu,
        focus: Option<FocusHandle>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.menu != Some(menu) {
            self.open_menu(menu, focus, cx);
        } else if let Some(target) = self.menu_highlight.take().filter(|_| focus.is_some()) {
            self.choose(target, cx);
        } else {
            self.close_menu();
            cx.notify();
        }
    }

    /// The other keys of a focused trigger. Returns whether the key was used.
    fn trigger_key(
        &mut self,
        menu: ToolbarMenu,
        key: &str,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let open = self.menu == Some(menu);
        match key {
            "down" | "up" if !open => self.open_menu(menu, window.focused(cx), cx),
            "down" | "up" | "home" | "end" if open => {
                let entries = self.menu_entries(menu);
                let choices: Vec<usize> = (0..entries.len())
                    .filter(|&index| entries[index].choice().is_some())
                    .collect();
                let at = choices.iter().position(|&index| {
                    entries[index].choice().map(|choice| &choice.target)
                        == self.menu_highlight.as_ref()
                });
                let last = choices.len().saturating_sub(1);
                let next = match (key, at) {
                    ("home", _) | ("down", None) => 0,
                    ("end", _) | ("up", None) => last,
                    ("down", Some(at)) => (at + 1).min(last),
                    (_, Some(at)) => at.saturating_sub(1),
                    _ => return false,
                };
                self.highlight_entry(&entries, choices.get(next).copied());
                cx.notify();
            }
            "escape" if open => {
                self.close_menu();
                cx.notify();
            }
            _ => return false,
        }
        true
    }

    fn menu_entries(&self, menu: ToolbarMenu) -> Vec<MenuEntry> {
        match menu {
            ToolbarMenu::Scope => self.scope_entries(),
            ToolbarMenu::BaseRef => self.base_ref_entries(),
        }
    }

    fn scope_entries(&self) -> Vec<MenuEntry> {
        let choice = |id: SharedString,
                      ax_id: SharedString,
                      ax_label: SharedString,
                      label: SharedString,
                      icon: Option<&'static str>,
                      hint: Option<SharedString>,
                      scope: DiffScope| {
            MenuEntry::Choice(MenuChoice {
                id,
                ax_id,
                ax_label,
                label,
                icon,
                hint,
                selected: self.scope == scope,
                target: MenuTarget::Scope(scope),
            })
        };
        let mut entries = Vec::new();
        if self.has_git() {
            entries.push(choice(
                "diff-scope-branch".into(),
                "diff.scope.diff-scope-branch".into(),
                "Changes (branch)".into(),
                "Changes (branch)".into(),
                Some("superhero/branch.svg"),
                None,
                DiffScope::Branch,
            ));
            entries.push(choice(
                "diff-scope-working-tree".into(),
                "diff.scope.diff-scope-working-tree".into(),
                "Uncommitted".into(),
                "Uncommitted".into(),
                Some("superhero/git-controls.svg"),
                None,
                DiffScope::WorkingTree,
            ));
            if !self.branch_commits.is_empty() {
                entries.push(MenuEntry::Separator);
                entries.push(MenuEntry::Heading("Commits"));
            }
            let mut ids = ListRowIds::new("panel.diff.scope-commit");
            for commit in self.branch_commits.iter().take(MENU_COMMITS) {
                let short_sha = &commit.sha[..commit.sha.len().min(7)];
                let row_id = ids.id_for(short_sha);
                let title = if commit.subject.trim().is_empty() {
                    short_sha
                } else {
                    &commit.subject
                };
                entries.push(choice(
                    row_id.clone(),
                    row_id,
                    format!("Commit {short_sha}").into(),
                    title.to_owned().into(),
                    Some("superhero/commit.svg"),
                    Some(short_sha.to_owned().into()),
                    DiffScope::Commit {
                        sha: commit.sha.clone(),
                        subject: commit.subject.clone(),
                    },
                ));
            }
        }
        if self.has_turns() {
            if self.has_git() {
                entries.push(MenuEntry::Separator);
                entries.push(MenuEntry::Heading("Thread turns"));
            }
            entries.push(choice(
                "diff-scope-all".into(),
                "panel.diff.scope-all".into(),
                "All changes".into(),
                "All turns".into(),
                None,
                None,
                DiffScope::AllChanges,
            ));
            let mut from = 0;
            for &to in &self.available_turns {
                let label = SharedString::from(format!("Turn {to}"));
                entries.push(choice(
                    format!("diff-scope-turn-{to}").into(),
                    format!("panel.diff.scope-turn.{to}").into(),
                    label.clone(),
                    label,
                    None,
                    None,
                    DiffScope::Turn { from, to },
                ));
                from = to;
            }
        }
        entries
    }

    fn base_ref_entries(&self) -> Vec<MenuEntry> {
        let mut entries = vec![MenuEntry::Choice(MenuChoice {
            id: "diff-base-ref-auto".into(),
            ax_id: "panel.diff.base-ref-auto".into(),
            ax_label: "Automatic base branch".into(),
            label: "Automatic".into(),
            icon: None,
            hint: None,
            selected: self.base_ref.is_none(),
            target: MenuTarget::BaseRef(None),
        })];
        let mut ids = ListRowIds::new("panel.diff.base-ref");
        entries.extend(self.available_refs.iter().map(|name| {
            let row_id = ids.id_for(name);
            MenuEntry::Choice(MenuChoice {
                id: row_id.clone(),
                ax_id: row_id,
                ax_label: name.clone().into(),
                label: name.clone().into(),
                icon: None,
                hint: None,
                selected: self.base_ref.as_deref() == Some(name.as_str()),
                target: MenuTarget::BaseRef(Some(name.clone())),
            })
        }));
        entries
    }

    /// The open menu, 4px under the bar's container and inside the panel.
    fn render_menu(&self, menu: ToolbarMenu, cx: &mut Context<'_, Self>) -> AnyElement {
        let tokens = &self.tokens;
        let fg = to_hsla(tokens.popover_foreground);
        let muted = to_hsla(tokens.muted_foreground);
        let line = to_hsla(tokens.glass_divider);
        let hover = to_hsla(tokens.shell_highlight);
        let (id, ax_id, label) = match menu {
            ToolbarMenu::Scope => ("diff-scope-menu", "panel.diff.scope-menu", "Diff scope"),
            ToolbarMenu::BaseRef => (
                "diff-base-ref-menu",
                "panel.diff.base-ref-menu",
                "Base branch",
            ),
        };
        let mut list = v_flex()
            .id(id)
            .a11y_group(ax_id, label)
            .test_support()
            .track_scroll(&self.menu_scroll)
            .w(px(MENU_WIDTH_PX))
            .max_h(px(MENU_MAX_HEIGHT_PX))
            .overflow_y_scroll()
            .rounded(px(chrome::MENU_RADIUS_PX))
            .bg(to_hsla(tokens.popover))
            .border_1()
            .border_color(to_hsla(tokens.shell_inner_border))
            .shadow_md()
            .p(px(4.0))
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .floating_surface();
        for entry in self.menu_entries(menu) {
            list = match entry {
                MenuEntry::Separator => list.child(
                    div()
                        .flex_shrink_0()
                        .my(px(4.0))
                        .h(px(1.0))
                        .w_full()
                        .bg(line),
                ),
                MenuEntry::Heading(text) => list.child(
                    div()
                        .flex_shrink_0()
                        .px(px(8.0))
                        .py(px(4.0))
                        .text_size(px(chrome::XS_TEXT_PX))
                        .text_color(muted)
                        .child(text),
                ),
                MenuEntry::Choice(choice) => {
                    let highlighted = self.menu_highlight.as_ref() == Some(&choice.target);
                    let color = if choice.selected || highlighted {
                        fg
                    } else {
                        muted
                    };
                    let target = choice.target;
                    list.child(
                        h_flex()
                            .id(choice.id)
                            .a11y_button(choice.ax_id, choice.ax_label)
                            .aria_selected(choice.selected)
                            .test_support()
                            .flex_shrink_0()
                            .h(px(chrome::MENU_ROW_HEIGHT_PX))
                            .px(px(8.0))
                            .gap(px(8.0))
                            .rounded(px(chrome::MENU_ROW_RADIUS_PX))
                            .cursor_pointer()
                            .text_color(color)
                            .when(highlighted, |el| el.bg(hover))
                            .hover(move |s| s.bg(hover).text_color(fg))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose(target.clone(), cx);
                            }))
                            .children(choice.icon.map(|icon| superhero_icon(icon, 14.0, color)))
                            .child(div().flex_1().min_w_0().truncate().child(choice.label))
                            .children(choice.hint.map(|hint| {
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(chrome::XS_TEXT_PX))
                                    .text_color(muted)
                                    .child(hint)
                            }))
                            .when(choice.selected, |el| {
                                el.child(superhero_icon("superhero/check.svg", 14.0, fg))
                            }),
                    )
                }
            };
        }
        // The trigger stands 2px inside its container.
        let below = (chrome::BAR_CONTROL_PX - chrome::BAR_BUTTON_PX) / 2.0 + chrome::BAR_INSET_PX;
        deferred(
            div().absolute().top_full().left_0().child(
                anchored()
                    .snap_to_window_with_margin(px(MENU_EDGE_PX))
                    .child(div().pt(px(below)).child(list)),
            ),
        )
        .with_priority(3)
        .into_any_element()
    }

    /// The press, keys and focus of a menu's trigger. A press leaves the focus where it was.
    fn trigger(
        &self,
        menu: ToolbarMenu,
        id: &'static str,
        ax_id: &'static str,
        label: String,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let open = self.menu == Some(menu);
        let state = if open {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        };
        let ring = self.focus_line();
        chrome::bar_button(id, &self.tokens, state)
            .a11y_button(ax_id, label)
            .aria_expanded(open)
            .tab_index(0)
            .focus_visible(move |s| s.shadow(vec![ring]))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let focus = match event {
                    ClickEvent::Keyboard(_) => window.focused(cx),
                    _ => None,
                };
                this.press_trigger(menu, focus, cx);
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified()
                    && this.trigger_key(menu, &event.keystroke.key, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
    }

    /// The lab's focus: one 1px line around the control's own shape.
    fn focus_line(&self) -> BoxShadow {
        BoxShadow {
            spread_radius: px(1.0),
            ..chrome::focus_ring(&self.tokens)
        }
    }

    /// What is compared: the scope and, for a branch, its base and head.
    fn render_source(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let tokens = &self.tokens;
        let fg = to_hsla(tokens.foreground);
        let muted = to_hsla(tokens.muted_foreground);
        let can_pick = self.has_git() || self.has_turns();
        let has_base = self.has_git() && self.scope == DiffScope::Branch;

        let scope = self.scope_label();
        let ax_label = format!("Diff scope: {scope}");
        let text = div()
            .id("diff-scope-label")
            .test_support()
            .min_w_0()
            .truncate()
            .child(scope);
        let scope_control = if can_pick {
            self.trigger(
                ToolbarMenu::Scope,
                "diff-scope-trigger",
                "diff.scope.trigger",
                ax_label,
                cx,
            )
            .flex_shrink_1()
            .min_w_0()
            .pl(px(8.0))
            // The chevron leaves 4px of its box free, so it stands 8px from the divider.
            .pr(px(if has_base { 2.0 } else { 8.0 }))
            .gap(px(6.0))
            .text_color(fg)
            .child(text)
            .child(superhero_icon(
                "superhero/chevron-down.svg",
                chrome::BAR_ICON_PX,
                fg,
            ))
            .test_support()
            .into_any_element()
        } else {
            h_flex()
                .id("diff-scope-trigger")
                .a11y_button("diff.scope.trigger", ax_label)
                .min_w_0()
                .h(px(chrome::BAR_BUTTON_PX))
                .px(px(8.0))
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(fg)
                .child(text)
                .test_support()
                .into_any_element()
        };
        // The base and head give way first, so a branch's scope keeps its word.
        let mut scope_slot = h_flex()
            .relative()
            .min_w_0()
            .flex_shrink(if has_base { 0.0 } else { 1.0 })
            .child(scope_control);
        if self.menu == Some(ToolbarMenu::Scope) && can_pick {
            scope_slot = scope_slot.child(self.render_menu(ToolbarMenu::Scope, cx));
        }

        let base_slot = has_base.then(|| {
            let base = self
                .resolved_base_ref
                .as_deref()
                .or(self.base_ref.as_deref())
                .unwrap_or("Automatic");
            let head = self.resolved_head_ref.as_deref().unwrap_or("HEAD");
            let label = format!("Compare base {base} to {head}");
            let trigger = self
                .trigger(
                    ToolbarMenu::BaseRef,
                    "diff-base-ref-trigger",
                    "diff.base-ref.trigger",
                    label.clone(),
                    cx,
                )
                .conn_tooltip(label, tokens)
                .flex_shrink_1()
                .min_w_0()
                .overflow_hidden()
                .pl(px(6.0))
                .pr(px(8.0))
                .gap(px(6.0))
                .font_weight(FontWeight::NORMAL)
                .child(
                    div()
                        .id("diff-base-label")
                        .test_support()
                        .min_w_0()
                        .truncate()
                        .child(base.to_owned()),
                )
                .child(superhero_icon("superhero/arrow-right.svg", 12.0, muted))
                .child(
                    // It gives way before the base does.
                    div()
                        .id("diff-head-label")
                        .test_support()
                        .flex_shrink(1000.0)
                        .min_w(px(HEAD_REF_MIN_WIDTH_PX))
                        .truncate()
                        .text_color(fg)
                        .child(head.to_owned()),
                )
                .test_support();
            h_flex()
                .relative()
                .min_w(px(BASE_REF_MIN_WIDTH_PX))
                .flex_shrink_1()
                .child(trigger)
                .when(self.menu == Some(ToolbarMenu::BaseRef), |slot| {
                    slot.child(self.render_menu(ToolbarMenu::BaseRef, cx))
                })
        });

        chrome::bar_group(tokens)
            .id("diff-source")
            .a11y_group("panel.diff.source", "Compared changes")
            .test_support()
            .flex_shrink_1()
            .min_w_0()
            .child(scope_slot)
            .when_some(base_slot, |el, slot| {
                el.child(
                    chrome::bar_divider(tokens)
                        .id("diff-source-divider")
                        .test_support(),
                )
                .child(slot)
            })
            .into_any_element()
    }

    fn render_action(&self, action: Action, cx: &mut Context<'_, Self>) -> AnyElement {
        let state = if action.pressed == Some(true) {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        };
        let ring = self.focus_line();
        let run = action.run;
        chrome::bar_button(action.id, &self.tokens, state)
            .a11y_button(action.ax_id, action.label)
            .when_some(action.pressed, |el, pressed| {
                el.aria_toggled(if pressed {
                    Toggled::True
                } else {
                    Toggled::False
                })
            })
            .test_support()
            .tab_index(0)
            .focus_visible(move |s| s.shadow(vec![ring]))
            // A press leaves the focus where it was, and still closes an open menu.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(move |this, _, _, cx| run(this, cx)))
            .conn_tooltip(action.tooltip, &self.tokens)
            .child(chrome::bar_icon(
                action.id,
                action.icon,
                &self.tokens,
                state,
            ))
            .into_any_element()
    }

    pub(crate) fn render_toolbar(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let tokens = &self.tokens;
        let muted = to_hsla(tokens.muted_foreground);
        let fit = PanelFit::of(self.panel_width.get());
        let files: &[_] = match &self.state {
            DiffLoadState::Loaded(files) => files,
            _ => &[],
        };
        let additions: usize = files.iter().map(|file| file.additions).sum();
        let deletions: usize = files.iter().map(|file| file.deletions).sum();
        let file_count = match files.len() {
            1 => "1 file".to_owned(),
            count => format!("{count} files"),
        };
        let split = self.view_mode == DiffViewMode::Split;

        let actions = [
            Action {
                id: "diff-refresh-btn",
                ax_id: "diff.refresh",
                label: "Refresh diff",
                tooltip: "Refresh diff",
                icon: "superhero/refresh.svg",
                pressed: None,
                run: |this, cx| this.reload(cx),
            },
            Action {
                id: "diff-whitespace-btn",
                ax_id: "diff.whitespace",
                label: "Ignore whitespace",
                tooltip: if self.ignore_whitespace {
                    "Show whitespace changes"
                } else {
                    "Ignore whitespace"
                },
                icon: "superhero/whitespace.svg",
                pressed: Some(self.ignore_whitespace),
                run: |this, cx| {
                    this.ignore_whitespace = !this.ignore_whitespace;
                    this.reload(cx);
                },
            },
            Action {
                id: "diff-mode-toggle-btn",
                ax_id: "panel.diff.mode-toggle",
                label: "Toggle split or unified diff",
                tooltip: if split { "Unified diff" } else { "Split diff" },
                icon: if split {
                    "superhero/diff-unified.svg"
                } else {
                    "superhero/diff-split.svg"
                },
                pressed: Some(split),
                run: Self::toggle_view_mode,
            },
            Action {
                id: "diff-wrap-btn",
                ax_id: "panel.diff.wrap",
                label: "Toggle line wrap",
                tooltip: "Wrap lines",
                icon: "superhero/wrap-lines.svg",
                pressed: Some(self.word_wrap),
                run: Self::toggle_word_wrap,
            },
            Action {
                id: "diff-tree-toggle-btn",
                ax_id: "panel.diff.tree-toggle",
                label: "Toggle file tree",
                tooltip: "Toggle file tree",
                icon: "superhero/file-tree.svg",
                pressed: Some(self.file_tree_open),
                run: |this, cx| {
                    this.file_tree_open = !this.file_tree_open;
                    cx.notify();
                },
            },
        ];

        chrome::bar(tokens, chrome::BarEdge::Top)
            .id("diff-toolbar")
            .a11y(Role::Toolbar, "panel.diff.toolbar", "Diff toolbar")
            .test_support()
            .child(self.render_source(cx))
            .when(!files.is_empty() && fit == PanelFit::Full, |el| {
                el.child(
                    div()
                        .id("diff-file-count")
                        .test_support()
                        .flex_shrink_0()
                        .px(px(8.0))
                        .child(muted_text(&file_count, muted)),
                )
            })
            .when(
                additions + deletions > 0 && fit != PanelFit::Narrow,
                |el| {
                    el.child(
                        div()
                            .id("diff-totals")
                            .test_support()
                            .flex_shrink_0()
                            .pr(px(8.0))
                            .child(crate::change_counts(additions, deletions, &self.palette)),
                    )
                },
            )
            // It takes the width that is left, and no gap of its own.
            .child(div().flex_1().ml(px(-chrome::BAR_INSET_PX)))
            .child(
                chrome::bar_group(tokens)
                    .id("diff-actions")
                    .a11y_group("panel.diff.actions", "Diff actions")
                    .test_support()
                    .children(actions.map(|action| self.render_action(action, cx))),
            )
            .into_any_element()
    }
}
