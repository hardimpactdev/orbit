//! The bar over an open file (the design lab's `FilesPanel`): the path in a container, the
//! file's own actions, then "More actions" and the explorer's button.
//!
//! The file's actions stand together: in a container of the bar while the path keeps enough
//! room beside it, else as the first lines of the "More actions" menu. [`Placement`] decides
//! from the bar's real width in the frame it is drawn in, so no frame shows them twice, cut off
//! or not at all. Both places draw [`FilesPanel::file_tools`] and run
//! [`FilesPanel::run_file_tool`].

use super::*;
use conn_ui::chrome::{self, BarButtonState};
use gpui_kit::{
    Anchor, AnyElement, Bounds, ClickEvent, Font, FontWeight, Role, Stateful, TextRun, Toggled,
    container_query, fill, linear_color_stop, linear_gradient, point, size,
};

/// The most a path claims beside the file's actions: its name and its folder. A shorter path
/// claims what it needs.
const PATH_MIN_PX: f32 = 200.0;
/// The extra room the actions need to come back, so a width at the limit does not switch them.
const PATH_SLACK_PX: f32 = 12.0;
/// A container's line and its padding, on both sides.
const GROUP_EDGES_PX: f32 = 4.0;
/// Around the crumbs in their container. A crumb pads its own text by [`CRUMB_PAD_PX`], so the
/// first letter stands where an address's does.
const TRAIL_START_PX: f32 = 6.0;
const TRAIL_END_PX: f32 = 8.0;
const CRUMB_MAX_PX: f32 = 160.0;
/// The button between two crumbs, with the space around it.
const CRUMB_CHEVRON_PX: f32 = 16.0 + 2.0 * CRUMB_PAD_PX;
/// Around plain text in a container.
pub(super) const TEXT_PAD_PX: f32 = 8.0;
/// Between the words of a chart's title, and after them.
const TITLE_GAP_PX: f32 = 8.0;
/// A narrower bar shows only the lock of "Read-only".
const READ_ONLY_WORDS_PX: f32 = 540.0;
pub(super) const LOCK_PX: f32 = 14.0;
/// From the "More actions" button to its menu.
const MENU_GAP_PX: f32 = 4.0;

/// Something the open file offers, in the order it is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FileTool {
    Browser,
    AddSelection,
    Annotations,
    View,
    Wrap,
    Copy,
}

/// How a [`FileTool`] looks and what it is called, in the bar and in the menu.
struct ToolLook {
    id: &'static str,
    ax_id: &'static str,
    icon: &'static str,
    /// The button's name: what a press does.
    label: String,
    tooltip: String,
    /// The menu line, where a check says whether it is on.
    menu_key: &'static str,
    menu_label: String,
    state: BarButtonState,
    /// Whether the menu line is a switch, and on.
    checked: Option<bool>,
}

/// Where the open file's actions stand.
#[derive(Debug, Default)]
pub(super) struct Placement {
    in_bar: bool,
    /// The file `in_bar` was decided for.
    file: Option<String>,
    /// The "More actions" button in the last frame: a press on it closes its own menu.
    more: Rc<Cell<Bounds<Pixels>>>,
}

impl Placement {
    /// Decides for `file`, whose path has `room` beside all its actions and is `path` wide.
    fn settle(&mut self, file: &str, room: f32, path: f32) {
        let fresh = self.file.as_deref() != Some(file);
        if fresh {
            self.file = Some(file.to_owned());
        }
        let slack = if fresh || self.in_bar {
            0.0
        } else {
            PATH_SLACK_PX
        };
        self.in_bar = room >= path.min(PATH_MIN_PX) + slack;
    }
}

/// The width of a container with `buttons` icon buttons.
fn group_width(buttons: usize) -> f32 {
    let gaps = 2.0 * buttons.saturating_sub(1) as f32;
    buttons as f32 * chrome::BAR_BUTTON_PX + gaps + GROUP_EDGES_PX
}

/// What a bar `width` wide leaves for the path beside containers of `tools` and `own` buttons.
fn path_room(width: f32, tools: usize, own: usize) -> f32 {
    width - 4.0 * chrome::BAR_INSET_PX - group_width(tools) - group_width(own)
}

/// The most actions `path` can have at once in one of its views, so that another view does not
/// move them. "Add selection" comes and goes with the selection and takes its room from the path.
fn most_tools(preview: &PreviewState) -> usize {
    let Some(path) = preview.path() else { return 0 };
    let kind = file_kind::preview_kind(path);
    let in_browser = usize::from(kind.opens_in_browser() && !orbit_document::is_orbit_path(path));
    match preview {
        PreviewState::Loaded { .. } => 2 + usize::from(kind.has_rendered_view()) + in_browser,
        PreviewState::Document { .. } => in_browser,
        _ => 0,
    }
}

/// Keeps the keyboard, and with it the editor's selection, where it is while a button of the bar
/// or its menu is pressed.
pub(super) fn keep_focus(_: &MouseDownEvent, window: &mut Window, cx: &mut App) {
    window.prevent_default();
    cx.stop_propagation();
}

/// The width of one line of `text`.
pub(super) fn text_width(text: &str, size: f32, font: Font, window: &Window) -> f32 {
    let run = TextRun {
        // The helper sets it from the text it draws.
        len: 0,
        font,
        color: gpui_kit::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = conn_ui::text::shape_single_line(window, text.to_owned(), px(size), run, None);
    f32::from(line.width).ceil()
}

fn medium(window: &Window) -> Font {
    Font {
        weight: FontWeight::MEDIUM,
        ..window.text_style().font()
    }
}

/// `icon`, turning once a second while `spinning`.
pub(super) fn spinning_icon(id: &'static str, icon: gpui_kit::Svg, spinning: bool) -> AnyElement {
    if !spinning {
        return icon.into_any_element();
    }
    icon.with_animation(
        id,
        Animation::new(std::time::Duration::from_secs(1)).repeat(),
        |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
    )
    .into_any_element()
}

impl FilesPanel {
    /// An icon button of a docked bar. The caller adds its click.
    pub(super) fn bar_icon_button(
        &self,
        id: &'static str,
        ax_id: &'static str,
        label: impl Into<SharedString>,
        tooltip: impl Into<SharedString>,
        icon: &'static str,
        state: BarButtonState,
    ) -> Stateful<gpui_kit::Div> {
        chrome::bar_button(id, &self.tokens, state)
            .a11y_button(ax_id, label)
            .conn_tooltip(tooltip, &self.tokens)
            .on_mouse_down(MouseButton::Left, keep_focus)
            .child(chrome::bar_icon(id, icon, &self.tokens, state))
    }

    /// The bar, laid out for the width it gets.
    pub(super) fn file_bar(
        navigator: Entity<navigator::Navigator>,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        let panel = cx.entity();
        container_query(move |size, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.render_file_bar(&navigator, f32::from(size.width), window, cx)
            })
        })
        .h(px(chrome::BAR_ROW_HEIGHT_PX))
        .flex_none()
    }

    fn render_file_bar(
        &mut self,
        navigator: &Entity<navigator::Navigator>,
        width: f32,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let bar = chrome::bar_row(&self.tokens)
            .id("files-file-bar")
            .test_support()
            .a11y(Role::Toolbar, "panel.files.file-toolbar", "File toolbar");
        let explorer = (self.orbit.is_none() && self.workspace_root.is_some())
            .then(|| self.render_navigator_toggle(navigator, cx));
        let Some(path) = self.preview.path().map(str::to_owned) else {
            // No file: only the explorer's button, at the end.
            return bar
                .justify_end()
                .children(explorer.map(|button| chrome::bar_group(&self.tokens).child(button)))
                .into_any_element();
        };

        // What is about the document or the panel, and always in the bar.
        let own = 1 + usize::from(explorer.is_some());
        let path_width = self.path_width(&path, width, window);
        let most = most_tools(&self.preview);
        if most > 0 && !self.more_menu_open() {
            self.file_bar
                .settle(&path, path_room(width, most, own), path_width);
        }
        let tools = self.file_tools(cx);
        let (in_bar, in_menu) = if self.file_bar.in_bar {
            (tools, Vec::new())
        } else {
            (Vec::new(), tools)
        };

        // An Orbit document has a menu only for the actions that do not fit.
        let more = (self.orbit.is_none() || !in_menu.is_empty())
            .then(|| self.render_more_button(&path, &in_menu, cx));
        let refresh = self.render_orbit_refresh(cx);
        let own = [more.is_some(), refresh.is_some(), explorer.is_some()]
            .into_iter()
            .filter(|shown| *shown)
            .count();
        let mut left = width - 2.0 * chrome::BAR_INSET_PX - path_width;
        for buttons in [in_bar.len(), own] {
            if buttons > 0 {
                left -= group_width(buttons) + chrome::BAR_INSET_PX;
            }
        }

        let trail = if self.orbit.is_some() {
            self.render_orbit_title(width < READ_ONLY_WORDS_PX, (-left).max(0.0), window)
        } else {
            self.render_breadcrumbs(&path, cx).into_any_element()
        };
        bar.child(
            chrome::bar_group(&self.tokens)
                .id("files-path")
                .test_support()
                .gap_0()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(trail)
                .children(self.render_mermaid_title(left, window)),
        )
        .children(self.render_crumb_menu(&path, cx))
        .when(!in_bar.is_empty(), |bar| {
            bar.child(
                chrome::bar_group(&self.tokens)
                    .id("files-file-controls")
                    .test_support()
                    .a11y_group("panel.files.file-controls", "File content")
                    .children(
                        in_bar
                            .into_iter()
                            .map(|tool| self.render_tool_button(tool, cx)),
                    ),
            )
        })
        .child(
            chrome::bar_group(&self.tokens)
                .id("files-file-actions")
                .test_support()
                .children(more)
                .children(refresh)
                .children(explorer),
        )
        .into_any_element()
    }

    /// What the path's container needs to show all of its text. A chart's title is not counted:
    /// it gives way first.
    fn path_width(&self, path: &str, bar_width: f32, window: &Window) -> f32 {
        let regular = window.text_style().font();
        if self.orbit.is_some() {
            let read_only = if bar_width < READ_ONLY_WORDS_PX {
                LOCK_PX
            } else {
                text_width(
                    orbit_document::READ_ONLY,
                    UI_TEXT_PX,
                    regular.clone(),
                    window,
                )
            };
            let words: f32 = self
                .orbit_title()
                .iter()
                .flat_map(orbit_document::OrbitTitle::words)
                .map(|text| text_width(text, UI_TEXT_PX, regular.clone(), window))
                .sum();
            return GROUP_EDGES_PX + words + read_only + 4.0 * TEXT_PAD_PX;
        }
        let crumbs = file_path::breadcrumbs(&self.project_name(), path);
        let chevrons = crumbs.len().saturating_sub(1) as f32 * CRUMB_CHEVRON_PX;
        let words: f32 = crumbs
            .iter()
            .map(|crumb| {
                let font = if crumb.is_file {
                    medium(window)
                } else {
                    regular.clone()
                };
                let text = text_width(&crumb.label, BREADCRUMB_TEXT_PX, font, window);
                (text + 2.0 * CRUMB_PAD_PX).min(CRUMB_MAX_PX)
            })
            .sum();
        GROUP_EDGES_PX + TRAIL_START_PX + words + chevrons + TRAIL_END_PX
    }

    /// What the open file offers now, in the order it is drawn.
    pub(super) fn file_tools(&self, cx: &App) -> Vec<FileTool> {
        let loaded = matches!(self.preview, PreviewState::Loaded { .. });
        let document = matches!(self.preview, PreviewState::Document { .. });
        let Some(path) = self.preview.path().filter(|_| loaded || document) else {
            return Vec::new();
        };
        let kind = file_kind::preview_kind(path);
        let rendered = kind.has_rendered_view() && self.render_preview;
        // An Orbit document is read-only text from Hub: it is no file of the thread to open in
        // the browser or to attach lines of.
        let workspace_file = !orbit_document::is_orbit_path(path);
        [
            (FileTool::Browser, workspace_file && kind.opens_in_browser()),
            (
                FileTool::AddSelection,
                workspace_file && self.has_selection(cx),
            ),
            // A file without a path from the project root takes no annotations.
            (
                FileTool::Annotations,
                rendered && kind == PreviewKind::Mermaid && self.diagram_file().is_some(),
            ),
            (FileTool::View, loaded && kind.has_rendered_view()),
            (FileTool::Wrap, loaded && !rendered),
            (FileTool::Copy, loaded),
        ]
        .into_iter()
        .filter_map(|(tool, offered)| offered.then_some(tool))
        .collect()
    }

    fn tool_look(&self, tool: FileTool) -> ToolLook {
        let look = |id, ax_id, menu_key, icon, label: &str| ToolLook {
            id,
            ax_id,
            icon,
            label: label.to_owned(),
            tooltip: label.to_owned(),
            menu_key,
            menu_label: label.to_owned(),
            state: BarButtonState::Idle,
            checked: None,
        };
        match tool {
            FileTool::Browser => look(
                "files-preview-browser-btn",
                "panel.files.preview-browser",
                "browser",
                "superhero/globe.svg",
                "Open file in browser",
            ),
            FileTool::AddSelection => look(
                "files-preview-attach-btn",
                "panel.files.attach",
                "attach",
                "superhero/attach.svg",
                "Add selection",
            ),
            FileTool::Annotations => {
                let waiting = self.annotations.counts().waiting;
                let label = if waiting > 0 {
                    format!("Annotations ({waiting} waiting)")
                } else {
                    "Annotations".to_owned()
                };
                ToolLook {
                    tooltip: format!("{label} (⌘⇧A to annotate)"),
                    state: if self.annotations.annotating {
                        BarButtonState::On
                    } else if self.annotations.queue_open {
                        BarButtonState::Open
                    } else {
                        BarButtonState::Idle
                    },
                    ..look(
                        "files-mermaid-annotations",
                        "panel.files.mermaid-annotations",
                        "annotations",
                        "superhero/comment-text.svg",
                        &label,
                    )
                }
            }
            FileTool::View => {
                let kind = self.preview.path().map(file_kind::preview_kind);
                let (icon, label) = match kind {
                    _ if self.render_preview => ("superhero/code.svg", "Show source"),
                    Some(PreviewKind::Markdown) => ("superhero/show.svg", "Preview Markdown"),
                    Some(PreviewKind::Mermaid) => ("superhero/show.svg", "Preview Mermaid"),
                    _ => ("superhero/table.svg", "Show table"),
                };
                look(
                    "files.preview-render",
                    "panel.files.preview-render",
                    "render",
                    icon,
                    label,
                )
            }
            FileTool::Wrap => {
                let on = self.prefs.word_wrap;
                ToolLook {
                    menu_label: "Wrap lines".to_owned(),
                    state: if on {
                        BarButtonState::Open
                    } else {
                        BarButtonState::Idle
                    },
                    checked: Some(on),
                    ..look(
                        "files-preview-wrap-btn",
                        "panel.files.preview-wrap",
                        "wrap",
                        "superhero/wrap-lines.svg",
                        if on {
                            "Disable word wrap"
                        } else {
                            "Enable word wrap"
                        },
                    )
                }
            }
            FileTool::Copy => {
                let (icon, label) = if self.copied {
                    ("superhero/check.svg", "Copied")
                } else {
                    ("superhero/copy.svg", "Copy contents")
                };
                look(
                    "files-preview-copy-btn",
                    "panel.files.preview-copy",
                    "copy",
                    icon,
                    label,
                )
            }
        }
    }

    /// Runs `tool` on the file that is shown now, from the bar or from the menu.
    pub(super) fn run_file_tool(
        &mut self,
        tool: FileTool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match tool {
            FileTool::Browser => self.open_in_browser(cx),
            FileTool::AddSelection => {
                if let Some(source) = self.selected_source(cx) {
                    cx.emit(FilesEvent::Attach(source));
                }
            }
            FileTool::Annotations => self.annotations.toggle_queue(),
            FileTool::View => self.toggle_rendered_view(),
            FileTool::Wrap => self.set_word_wrap(!self.prefs.word_wrap, window, cx),
            FileTool::Copy => {
                if let PreviewState::Loaded { raw_contents, .. } = &self.preview {
                    cx.write_to_clipboard(ClipboardItem::new_string(raw_contents.clone()));
                    self.show_copied(cx);
                }
            }
        }
        cx.notify();
    }

    fn render_tool_button(&self, tool: FileTool, cx: &mut Context<'_, Self>) -> AnyElement {
        let look = self.tool_look(tool);
        self.bar_icon_button(
            look.id,
            look.ax_id,
            look.label,
            look.tooltip,
            look.icon,
            look.state,
        )
        .when(tool == FileTool::Annotations, |button| {
            button.aria_expanded(self.annotations.queue_open)
        })
        .on_click(cx.listener(move |this, _, window, cx| this.run_file_tool(tool, window, cx)))
        .test_support()
        .into_any_element()
    }

    /// `tool` as a line of the "More actions" menu.
    pub(super) fn render_tool_row(&self, tool: FileTool, cx: &mut Context<'_, Self>) -> AnyElement {
        let look = self.tool_look(tool);
        let marked = look.checked.unwrap_or(look.state == BarButtonState::On);
        self.menu_row(look.menu_key, look.menu_label, look.icon, marked)
            .map(|row| match look.checked {
                Some(on) => row.role(Role::MenuItemCheckBox).aria_toggled(if on {
                    Toggled::True
                } else {
                    Toggled::False
                }),
                None => row,
            })
            .on_mouse_down(MouseButton::Left, keep_focus)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.row_menu = None;
                this.run_file_tool(tool, window, cx);
            }))
            .test_support()
            .into_any_element()
    }

    /// Whether the menu of the "More actions" button is open. A tree row's is not it.
    pub(super) fn more_menu_open(&self) -> bool {
        self.row_menu
            .as_ref()
            .is_some_and(|menu| menu.place == MenuPlace::MoreButton)
    }

    /// Closes the "More actions" menu: the file it is about is no longer the one shown.
    pub(super) fn close_more_menu(&mut self) {
        if self.more_menu_open() {
            self.row_menu = None;
        }
    }

    /// Whether `position` is on the "More actions" button.
    pub(super) fn on_more_button(&self, position: Point<Pixels>) -> bool {
        self.file_bar.more.get().contains(&position)
    }

    /// The "More actions" button with its menu, which hangs from it and so follows it when the
    /// panel changes size.
    fn render_more_button(
        &self,
        path: &str,
        tools: &[FileTool],
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let open = self.more_menu_open();
        let state = if open {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        };
        let bounds = self.file_bar.more.clone();
        let menu_path = path.to_owned();
        let button = self
            .bar_icon_button(
                "files-preview-more-btn",
                "panel.files.preview-more",
                "More actions",
                "More actions",
                "superhero/more-horizontal.svg",
                state,
            )
            .aria_expanded(open)
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.row_menu = (!this.more_menu_open()).then(|| RowMenu {
                    path: menu_path.clone(),
                    place: MenuPlace::MoreButton,
                });
                cx.notify();
            }))
            .test_support();
        let menu = open.then(|| {
            div()
                .absolute()
                .top(px(chrome::BAR_BUTTON_PX + MENU_GAP_PX))
                .right_0()
                .size_0()
                .child(
                    deferred(
                        anchored()
                            .anchor(Anchor::TopRight)
                            .snap_to_window_with_margin(px(chrome::BAR_INSET_PX))
                            .child(self.render_menu_card(path, tools, cx)),
                    )
                    .with_priority(7),
                )
        });
        div()
            .relative()
            .flex_none()
            .child(button)
            .child(
                canvas(move |at, _, _| bounds.set(at), |_, (), _, _| {})
                    .absolute()
                    .inset_0(),
            )
            .children(menu)
            .into_any_element()
    }

    fn render_navigator_toggle(
        &self,
        navigator: &Entity<navigator::Navigator>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let open = navigator.read(cx).open;
        let label = if open {
            "Hide file explorer"
        } else {
            "Show file explorer"
        };
        let navigator = navigator.clone();
        self.bar_icon_button(
            "files-toggle-navigator",
            "panel.files.toggle-navigator",
            label,
            label,
            "superhero/file-tree.svg",
            if open {
                BarButtonState::Open
            } else {
                BarButtonState::Idle
            },
        )
        .aria_expanded(open)
        .tab_index(0)
        .on_click(cx.listener(move |_, _, _, cx| {
            navigator.update(cx, |state, _| state.toggle());
            cx.notify();
        }))
        .test_support()
        .into_any_element()
    }

    /// The breadcrumb trail (`FileBreadcrumbs`): the project, each folder and the file. A folder
    /// crumb reveals that folder in the tree; the chevron after it opens its contents menu.
    fn render_breadcrumbs(
        &self,
        path: &str,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let active_bg = to_hsla(self.tokens.shell_highlight);
        let project = self.project_name();
        let crumbs = file_path::breadcrumbs(&project, path);
        let last = crumbs.len().saturating_sub(1);
        let mut row = h_flex()
            .id("files-breadcrumbs")
            .test_support()
            .a11y_group("panel.files.breadcrumbs", "File path")
            .w_full()
            .items_center()
            .overflow_x_scroll()
            .track_scroll(&self.crumb_scroll)
            .text_size(px(BREADCRUMB_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX));
        // A long trail scrolls. A new path starts at its end, where the file is, and a trail at
        // its end stays there when a control beside it comes or goes: the layout stops the
        // scroll at the end.
        let (offset, reach) = (
            self.crumb_scroll.offset().x,
            self.crumb_scroll.max_offset().x,
        );
        let new_path = self.crumbs_scrolled_for.borrow().as_deref() != Some(path);
        if new_path || reach + offset < px(1.0) {
            self.crumb_scroll.set_offset(point(
                -px(CRUMB_MAX_PX) * (crumbs.len() * 2) as f32,
                px(0.0),
            ));
        }
        if new_path {
            *self.crumbs_scrolled_for.borrow_mut() = Some(path.to_owned());
        }
        for (index, crumb) in crumbs.into_iter().enumerate() {
            let Crumb {
                label,
                path: crumb_path,
                is_file,
            } = crumb;
            let slug = format!("{index}");
            let crumb_id = format!("panel.files.crumb.{slug}");
            let item = div()
                .id(SharedString::from(format!("files-crumb-{slug}")))
                .test_support()
                .flex_shrink_0()
                .max_w(px(CRUMB_MAX_PX))
                .px(px(CRUMB_PAD_PX));
            let item = if is_file {
                item.a11y_group(crumb_id, label.clone())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg)
            } else {
                let reveal_path = crumb_path.clone();
                item.a11y_button(crumb_id, label.clone())
                    .cursor_pointer()
                    .text_color(muted)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.reveal_folder(reveal_path.clone(), cx);
                    }))
            };
            row = row.child(
                item.child(
                    div()
                        .relative()
                        .top(px(-1.0))
                        .truncate()
                        .child(label.clone()),
                ),
            );
            if index < last {
                let menu_root = crumb_path;
                let open = self
                    .crumb_menu
                    .as_ref()
                    .is_some_and(|m| m.root == menu_root);
                row = row.child(
                    div()
                        .id(SharedString::from(format!("files-crumb-menu-{slug}")))
                        .a11y_button(
                            format!("panel.files.crumb-menu.{slug}"),
                            format!("Browse {label}"),
                        )
                        .flex_shrink_0()
                        .mx(px(CRUMB_PAD_PX))
                        .w(px(16.0))
                        .h(px(20.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .when(open, |el| el.bg(active_bg))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.open_crumb_menu(menu_root.clone(), event.position, cx);
                            }),
                        )
                        .child(superhero_icon(
                            "superhero/chevron-right.svg",
                            12.0,
                            muted.opacity(0.6),
                        )),
                );
            }
        }
        // Fades at the edges that have more crumbs beyond them (`FileBreadcrumbs` mask), into
        // the container. Painted after the trail is laid out, so they match this frame's scroll.
        let scroll = self.crumb_scroll.clone();
        let ground = chrome::bar_fill(&self.tokens);
        let fades = canvas(
            |_, _, _| {},
            move |bounds, (), window, _| {
                let clear = ground.opacity(0.0);
                let strip = size(px(CRUMB_FADE_PX), bounds.size.height);
                let mut fade = |x: Pixels, from, to| {
                    window.paint_quad(fill(
                        Bounds::new(point(x, bounds.top()), strip),
                        linear_gradient(
                            90.0,
                            linear_color_stop(from, 0.0),
                            linear_color_stop(to, 1.0),
                        ),
                    ));
                };
                let (offset, reach) = (scroll.offset().x, scroll.max_offset().x);
                if offset < px(-0.5) {
                    fade(bounds.left(), ground, clear);
                }
                if reach + offset > px(0.5) {
                    fade(bounds.right() - strip.width, clear, ground);
                }
            },
        )
        .absolute()
        .inset_0();
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .ml(px(TRAIL_START_PX))
            .mr(px(TRAIL_END_PX))
            .child(row)
            .child(fades)
    }

    /// A drawn chart's title at the end of its path, as Orbit's own header shows it: "Flow", the
    /// chart's kind and its review status. In the `room` the path leaves, the parts that do not
    /// fit stay away: the status first, then the title.
    fn render_mermaid_title(&self, room: f32, window: &Window) -> Option<AnyElement> {
        let view = self
            .mermaid
            .as_ref()
            .filter(|view| self.render_preview && view.zoom.is_some())?;
        let chart = &view.chart;
        let mono = gpui_kit::font(conn_ui::theme::MONO_FONT);
        let title = text_width("Flow", UI_TEXT_PX, medium(window), window)
            + TITLE_GAP_PX
            + text_width(&chart.kind, STATUS_TEXT_PX, mono.clone(), window)
            + TITLE_GAP_PX;
        if room < title {
            return None;
        }
        let regular = window.text_style().font();
        let status = chart.status.filter(|status| {
            room >= title + text_width(status, STATUS_TEXT_PX, regular, window) + TITLE_GAP_PX
        });
        let label = match chart.status {
            Some(status) => format!("Flow {}, {status}", chart.kind),
            None => format!("Flow {}", chart.kind),
        };
        Some(
            h_flex()
                .id("files-mermaid-title")
                .test_support()
                // Its tooltip names the chart in full, whatever has room.
                .conn_tooltip(
                    format!("{label}. Click a step for details · ↑ ↓ move"),
                    &self.tokens,
                )
                .a11y_group("panel.files.mermaid-title", label)
                .flex_none()
                .items_center()
                .gap(px(TITLE_GAP_PX))
                .pr(px(TITLE_GAP_PX))
                .whitespace_nowrap()
                .line_height(px(UI_LINE_HEIGHT_PX))
                .child(
                    div()
                        .text_size(px(UI_TEXT_PX))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(to_hsla(self.tokens.foreground))
                        .child("Flow"),
                )
                .child(
                    div()
                        .font(mono)
                        .text_size(px(STATUS_TEXT_PX))
                        .text_color(to_hsla(self.tokens.muted_foreground))
                        .child(chart.kind.clone()),
                )
                .children(status.map(|status| {
                    div()
                        .id("files-mermaid-status")
                        .test_support()
                        .text_size(px(STATUS_TEXT_PX))
                        .text_color(to_hsla(if status == "reviewed" {
                            self.tokens.success
                        } else {
                            self.tokens.warning
                        }))
                        .child(status)
                }))
                .into_any_element(),
        )
    }

    /// A drawn chart's zoom group, which floats at the bottom right of it: zoom out, the level
    /// the page reports, zoom in and fit.
    pub(super) fn render_mermaid_zoom(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        let zoom = self
            .mermaid
            .as_ref()
            .filter(|_| self.render_preview)?
            .zoom?;
        let button = |id, ax_id, label: &'static str, tooltip: &'static str, icon, command| {
            self.bar_icon_button(id, ax_id, label, tooltip, icon, BarButtonState::Idle)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.mermaid_command(command, window, cx);
                }))
                .test_support()
        };
        Some(
            chrome::bar_group(&self.tokens)
                .id("files-mermaid-zoom")
                .test_support()
                .a11y_group("panel.files.mermaid-zoom", "Diagram zoom")
                // Hover and clicks stay off the chart under it; scrolling still pans the chart.
                .block_mouse_except_scroll()
                .absolute()
                .bottom(px(chrome::BAR_INSET_PX))
                .right(px(chrome::BAR_INSET_PX))
                .child(button(
                    "files-mermaid-zoom-out",
                    "panel.files.mermaid-zoom-out",
                    "Zoom out",
                    "Zoom out (⌘−)",
                    "superhero/remove.svg",
                    mermaid::Command::ZoomOut,
                ))
                .child(
                    div()
                        .id("files-mermaid-zoom-level")
                        .test_support()
                        .a11y(
                            Role::Status,
                            "panel.files.mermaid-zoom-level",
                            format!("Zoom {zoom}%"),
                        )
                        .min_w(px(40.0))
                        .text_center()
                        .text_size(px(STATUS_TEXT_PX))
                        .text_color(to_hsla(self.tokens.muted_foreground))
                        .child(format!("{zoom}%")),
                )
                .child(button(
                    "files-mermaid-zoom-in",
                    "panel.files.mermaid-zoom-in",
                    "Zoom in",
                    "Zoom in (⌘+)",
                    "superhero/add.svg",
                    mermaid::Command::ZoomIn,
                ))
                .child(button(
                    "files-mermaid-fit",
                    "panel.files.mermaid-fit",
                    "Fit diagram",
                    "Fit diagram (⌘0)",
                    "superhero/fit-scan.svg",
                    mermaid::Command::Fit,
                ))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{loaded, open_panel, open_panel_with};
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{AnyWindowHandle, Focusable as _, TestAppContext};

    const CHART: &str =
        "sequenceDiagram\n%% kind: tool.sync\n%% status: draft\nparticipant A\nA->>A: hi";
    const LONG: &str = "app/Http/Controllers/Checkout/OrderController";

    /// Every action's button, with its line in the menu.
    const TOOLS: [(FileTool, &str, &str); 6] = [
        (
            FileTool::Browser,
            "files-preview-browser-btn",
            "files-row-menu-browser",
        ),
        (
            FileTool::AddSelection,
            "files-preview-attach-btn",
            "files-row-menu-attach",
        ),
        (
            FileTool::Annotations,
            "files-mermaid-annotations",
            "files-row-menu-annotations",
        ),
        (
            FileTool::View,
            "files.preview-render",
            "files-row-menu-render",
        ),
        (
            FileTool::Wrap,
            "files-preview-wrap-btn",
            "files-row-menu-wrap",
        ),
        (
            FileTool::Copy,
            "files-preview-copy-btn",
            "files-row-menu-copy",
        ),
    ];

    fn at_width(width: f32) -> gpui_kit::WindowOptions {
        gpui_kit::WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::Windowed(Bounds::new(
                Point::default(),
                size(px(width), px(400.0)),
            ))),
            ..Default::default()
        }
    }

    fn resize(cx: &mut TestAppContext, window: AnyWindowHandle, width: f32) {
        cx.simulate_window_resize(window, size(px(width), px(400.0)));
    }

    /// One frame, and what the bar shows in it: whether the actions stand in it. Fails when an
    /// action the file offers is missing, shown twice, cut off or under something else.
    fn frame(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        files: &Entity<FilesPanel>,
        width: f32,
    ) -> bool {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let bar = window.find("files-file-bar").bounds();
            assert_eq!((bar.size.width, bar.size.height), (px(width), px(36.0)));
            let path = window.find("files-path").bounds();
            let own = window.find("files-file-actions").bounds();
            assert_eq!(path.left(), px(4.0));
            assert_eq!(own.right(), bar.right() - px(4.0), "at {width}px");
            assert!(path.size.width > px(0.0) && path.right() + px(4.0) <= own.left());
            let offered = files.read(cx).file_tools(cx);
            assert!(!offered.is_empty());
            let in_bar = window.try_find("files-file-controls").map(|g| g.bounds());
            if let Some(group) = in_bar {
                assert_eq!(group.left(), path.right() + px(4.0));
                assert_eq!(group.right(), own.left() - px(4.0));
                assert_eq!(group.size.width, px(group_width(offered.len())));
            }
            let menu = window.try_find("files-row-menu").map(|m| m.bounds());
            assert_eq!(menu.is_some(), files.read(cx).more_menu_open());
            for (tool, button, line) in TOOLS {
                let button = window.find_all(button);
                let line = window.find_all(line);
                let shown = usize::from(offered.contains(&tool));
                match (in_bar, menu) {
                    (Some(group), _) => {
                        assert_eq!((button.len(), line.len()), (shown, 0), "{tool:?} {width}");
                        for button in button {
                            let at = button.bounds();
                            assert_eq!(at.size, size(px(24.0), px(24.0)));
                            assert!(at.left() > group.left() && at.right() < group.right());
                        }
                    }
                    (None, Some(menu)) => {
                        assert_eq!((button.len(), line.len()), (0, shown), "{tool:?} {width}");
                        for line in line {
                            assert!(menu.contains(&line.bounds().center()));
                        }
                    }
                    // In the closed menu.
                    (None, None) => assert_eq!((button.len(), line.len()), (0, 0)),
                }
            }
            in_bar.is_some()
        })
        .unwrap()
    }

    /// Shrinks and widens the panel in 1px steps. Every width settles in its first frame, the
    /// actions leave once and come back once, 12px later. Returns the last width they fit at.
    fn sweep(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        files: &Entity<FilesPanel>,
        (narrow, wide): (i32, i32),
    ) -> f32 {
        let mut turns = Vec::new();
        resize(cx, window, wide as f32);
        let mut was = frame(cx, window, files, wide as f32);
        assert!(was, "a wide bar has the actions");
        for width in (narrow..wide).rev().chain(narrow..=wide) {
            resize(cx, window, width as f32);
            let now = frame(cx, window, files, width as f32);
            assert_eq!(
                frame(cx, window, files, width as f32),
                now,
                "it switches back at {width}px"
            );
            if now != was {
                turns.push(width);
                was = now;
            }
        }
        assert_eq!(turns.len(), 2, "{turns:?}");
        let last_fit = turns[0] + 1;
        assert_eq!(turns[1], last_fit + 12);
        last_fit as f32
    }

    fn draw_chart(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        files: &Entity<FilesPanel>,
        zoom: u16,
    ) {
        cx.update_window(window, |_, window, cx| {
            files.update(cx, |files, cx| files.set_render_preview_for_test(true, cx));
            window.render_frame(cx);
        })
        .unwrap();
        cx.update(|cx| {
            let view = files.read(cx).mermaid.as_ref().expect("a drawn chart");
            view.surface.clone().update(cx, |_, cx| {
                cx.emit(SurfaceEvent::Message(serde_json::json!({"zoom": zoom})));
            });
        });
    }

    #[test]
    fn the_path_keeps_its_text_or_200px_and_the_actions_need_12px_more_to_return() {
        assert_eq!(group_width(1), 28.0);
        assert_eq!(group_width(3), 80.0);
        // 16px of gaps, three actions, and the menu's and the explorer's buttons.
        assert_eq!(path_room(350.0, 3, 2), 200.0);
        let mut place = Placement::default();
        let mut at = |file: &str, room, path| {
            place.settle(file, room, path);
            place.in_bar
        };
        assert!(at("a", 200.0, 640.0), "a long path claims 200px");
        assert!(!at("a", 199.0, 640.0));
        assert!(!at("a", 211.0, 640.0));
        assert!(at("a", 212.0, 640.0));
        assert!(!at("a", 199.0, 640.0));
        assert!(at("b", 200.0, 640.0), "another file starts afresh");
        assert!(at("c", 90.0, 90.0), "a short path claims its text");
        assert!(!at("c", 89.0, 90.0));
    }

    /// Source, rendered and browser files, with short and long paths, with a selection: each
    /// action is in the bar or in the menu at every width, once and whole.
    #[gpui_kit::test]
    fn every_action_stands_in_the_bar_or_the_menu_at_every_width(cx: &mut TestAppContext) {
        let long_html = format!("{LONG}.html");
        let long_php = format!("{LONG}.php");
        // The gaps, and a path that is long.
        let limit = |tools, own| 200.0 + 16.0 + group_width(tools) + group_width(own);
        for (path, tools) in [
            ("a.rs", 2),
            (long_php.as_str(), 2),
            ("a.csv", 3),
            (long_html.as_str(), 3),
        ] {
            let (window, files) = open_panel_with(cx, path, "one\ntwo\n", at_width(520.0));
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let editor = files.read(cx).editor.clone().expect("the source");
                editor.update(cx, |editor, cx| editor.set_selected_range(0..3, cx));
            })
            .unwrap();
            let fits = sweep(cx, window, &files, (180, 460));
            if path.starts_with("app/") {
                assert_eq!(fits, limit(tools, 1), "{path}");
            } else {
                assert!(fits < limit(tools, 1) - 40.0, "{path} is short: {fits}");
            }
        }
    }

    /// While the actions stand in the bar, a short path is never cut.
    #[gpui_kit::test]
    fn a_short_path_shows_whole_beside_the_actions(cx: &mut TestAppContext) {
        let (window, files) = open_panel_with(cx, "docs/a.rs", "x\n", at_width(520.0));
        for width in (180..=460).rev() {
            resize(cx, window, width as f32);
            if frame(cx, window, &files, width as f32) {
                cx.update(|cx| {
                    let cut = files.read(cx).crumb_scroll.max_offset().x;
                    assert_eq!(cut, px(0.0), "cut at {width}px");
                });
            }
        }
        // A long one keeps its end, the file's name, in view at every width.
        let path = format!("{LONG}.php");
        let (window, files) = open_panel_with(cx, &path, "x\n", at_width(520.0));
        for width in (200..=900_u16)
            .step_by(7)
            .rev()
            .chain((200..=900).step_by(7))
        {
            resize(cx, window, width as f32);
            frame(cx, window, &files, width as f32);
            cx.update(|cx| {
                let trail = &files.read(cx).crumb_scroll;
                assert_eq!(trail.offset().x, -trail.max_offset().x, "at {width}px");
            });
        }
    }

    /// The menu stays as it was opened while the panel changes size: nothing joins or leaves
    /// it, and it hangs from its button. Closed, the actions go where the width puts them. The
    /// editor keeps the keyboard, its selection and its scroll throughout.
    #[gpui_kit::test]
    fn an_open_menu_holds_the_actions_in_place(cx: &mut TestAppContext) {
        let path = format!("{LONG}.php");
        let text = "let value = 1;\n".repeat(200);
        let (window, files) = open_panel_with(cx, &path, &text, at_width(600.0));
        let editor = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.render_frame(cx);
                let editor = files.read(cx).editor.clone().expect("the source");
                editor.update(cx, |editor, cx| {
                    editor.focus(window, cx);
                    editor.set_selected_range(1500..1514, cx);
                    editor.set_scroll_offset(point(px(0.0), px(-900.0)), cx);
                });
                window.render_frame(cx);
                editor
            })
            .unwrap();
        let kept = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                let state = editor.read(cx);
                (
                    state.focus_handle(cx).is_focused(window),
                    state.selected_range(),
                    state.scroll_offset(),
                )
            })
            .unwrap()
        };
        let before = kept(cx);
        assert!(before.0);
        assert!(before.2.y < px(-800.0));
        let press_more = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.click("files-preview-more-btn", cx);
            })
            .unwrap();
        };
        let hangs = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, _| {
                let button = window.find("files-preview-more-btn").bounds();
                let menu = window.find("files-row-menu").bounds();
                assert_eq!(menu.top(), button.bottom() + px(MENU_GAP_PX));
                assert_eq!(menu.right(), button.right());
            })
            .unwrap();
        };
        for (opened, widths) in [(600, 240..=600), (240, 240..=600)] {
            resize(cx, window, opened as f32);
            let in_bar = frame(cx, window, &files, opened as f32);
            assert_eq!(in_bar, opened == 600);
            press_more(cx);
            for width in widths.clone().rev().chain(widths) {
                resize(cx, window, width as f32);
                if in_bar && width < 330 {
                    // Held in the bar, the actions take their room from the path.
                    cx.update_window(window, |_, window, cx| {
                        window.render_frame(cx);
                        assert!(window.try_find("files-file-controls").is_some());
                        assert!(window.try_find("files-row-menu-copy").is_none());
                    })
                    .unwrap();
                } else {
                    assert_eq!(frame(cx, window, &files, width as f32), in_bar);
                }
                hangs(cx);
            }
            assert_eq!(kept(cx), before);
            // The same button closes it, and the actions move at once.
            resize(cx, window, 840.0 - opened as f32);
            press_more(cx);
            cx.update(|cx| assert!(files.read(cx).row_menu.is_none()));
            assert_eq!(
                frame(cx, window, &files, 840.0 - opened as f32),
                opened == 240
            );
            assert_eq!(kept(cx), before);
        }
    }

    /// Both places run the same actions: wrap, copy and the added selection from the menu do
    /// what the buttons do, close the menu and leave the editor's focus and selection.
    #[gpui_kit::test]
    fn the_menu_runs_the_same_actions_as_the_bar(cx: &mut TestAppContext) {
        let path = format!("{LONG}.php");
        let mut results = Vec::new();
        for width in [600.0, 260.0] {
            let (window, files) = open_panel_with(cx, &path, "first\nsecond\n", at_width(width));
            let attached = Rc::new(std::cell::RefCell::new(Vec::new()));
            cx.update(|cx| {
                let attached = attached.clone();
                cx.subscribe(&files, move |_, event: &FilesEvent, _| {
                    if let FilesEvent::Attach(source) = event {
                        attached.borrow_mut().push(source.text.clone());
                    }
                })
                .detach();
                cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
            });
            let run = |cx: &mut TestAppContext, tool: FileTool| {
                let (_, button, line) = TOOLS[TOOLS.iter().position(|t| t.0 == tool).unwrap()];
                cx.update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    if width < 300.0 {
                        window.click("files-preview-more-btn", cx);
                        window.click(line, cx);
                        assert!(files.read(cx).row_menu.is_none(), "it closes the menu");
                    } else {
                        window.click(button, cx);
                    }
                })
                .unwrap();
            };
            let editor = cx
                .update_window(window, |_, window, cx| {
                    window.render_frame(cx);
                    let editor = files.read(cx).editor.clone().expect("the source");
                    editor.update(cx, |editor, cx| {
                        editor.focus(window, cx);
                        editor.set_selected_range(6..12, cx);
                    });
                    editor
                })
                .unwrap();
            run(cx, FileTool::AddSelection);
            run(cx, FileTool::Wrap);
            run(cx, FileTool::Copy);
            results.push(
                cx.update_window(window, |_, window, cx| {
                    let files = files.read(cx);
                    assert!(files.copied);
                    assert!(editor.read(cx).focus_handle(cx).is_focused(window));
                    assert_eq!(files.selected_source(cx).expect("kept").text, "second");
                    (
                        attached.borrow().clone(),
                        files.prefs.word_wrap,
                        cx.read_from_clipboard().and_then(|item| item.text()),
                    )
                })
                .unwrap(),
            );
        }
        let expected = (
            vec!["second".to_owned()],
            true,
            Some("first\nsecond\n".to_owned()),
        );
        assert_eq!(results, [expected.clone(), expected]);
    }

    /// The menu says in words what is on, and is about the file it was opened for: another file
    /// closes it.
    #[gpui_kit::test]
    fn the_menu_checks_what_is_on_and_closes_with_its_file(cx: &mut TestAppContext) {
        let (window, files) = open_panel_with(cx, LONG, "text\n", at_width(260.0));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("files-preview-more-btn", cx);
            assert!(window.try_find_by_label("Wrap lines").is_some());
            assert!(window.try_find_by_label("Add to chat").is_some());
            window.click("files-row-menu-wrap", cx);
            assert!(files.read(cx).tool_look(FileTool::Wrap).checked == Some(true));
            window.click("files-preview-more-btn", cx);
            assert!(files.read(cx).more_menu_open());
            files.update(cx, |files, cx| {
                files.present(loaded("other.rs", "x\n"), cx);
            });
            window.render_frame(cx);
            assert!(files.read(cx).row_menu.is_none());
            assert!(window.try_find("files-row-menu").is_none());
        })
        .unwrap();
    }

    /// A drawn chart's title gives way before its path, the status first. The zoom group floats
    /// at the bottom right, whole, at every width, and Annotations moves with the others. The
    /// row settles in the first frame of every width.
    #[gpui_kit::test]
    fn mermaid_chrome_settles_at_every_narrow_width(cx: &mut TestAppContext) {
        let (window, files) =
            open_panel_with(cx, "docs/flows/tool/sync.mmd", CHART, at_width(700.0));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            files.update(cx, |files, cx| files.set_render_preview_for_test(true, cx));
            window.render_frame(cx);
            // Nothing shows before the page has drawn the chart.
            assert!(window.try_find("files-mermaid-zoom").is_none());
            assert!(window.try_find("files-mermaid-title").is_none());
        })
        .unwrap();
        draw_chart(cx, window, &files, 88);
        let fits = sweep(cx, window, &files, (200, 520));
        assert_eq!(fits, 200.0 + 16.0 + group_width(3) + group_width(1));
        let mut parts = Vec::new();
        for width in (200..=700).rev() {
            resize(cx, window, width as f32);
            frame(cx, window, &files, width as f32);
            cx.update_window(window, |_, window, cx| {
                let view = window.find("file-preview-viewport").bounds();
                let zoom = window.find("files-mermaid-zoom").bounds();
                assert_eq!(zoom.right(), view.right() - px(4.0));
                assert_eq!(zoom.bottom(), view.bottom() - px(4.0));
                assert!(zoom.left() >= view.left());
                let path = window.find("files-path").bounds();
                let title = window.try_find("files-mermaid-title").map(|t| t.bounds());
                if let Some(title) = title {
                    assert!(title.right() <= path.right(), "cut at {width}px");
                    let cut = files.read(cx).crumb_scroll.max_offset().x;
                    assert_eq!(cut, px(0.0), "the path gives way at {width}px");
                }
                let status = window.try_find("files-mermaid-status").is_some();
                let shown = (title.is_some(), status);
                if parts.last() != Some(&shown) {
                    parts.push(shown);
                }
            })
            .unwrap();
        }
        assert_eq!(parts[0], (true, true));
        assert_eq!(parts.last(), Some(&(false, false)));
        assert!(!parts.contains(&(false, true)), "{parts:?}");
    }

    /// The zoom level follows the page, its buttons leave the view alone, and the source has
    /// neither title nor zoom.
    #[gpui_kit::test]
    fn mermaid_title_and_zoom_follow_the_page(cx: &mut TestAppContext) {
        let (window, files) = open_panel(cx, "docs/flows/tool/sync.mmd", CHART);
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        draw_chart(cx, window, &files, 88);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Zoom 88%").is_some());
            assert!(window.try_find_by_label("Flow tool.sync, draft").is_some());
            for label in ["Zoom out", "Zoom in", "Fit diagram"] {
                let button = window.find_by_label(label).bounds();
                assert_eq!(button.size, size(px(24.0), px(24.0)), "{label}");
            }
            window.click("files-mermaid-fit", cx);
            assert!(files.read(cx).render_preview);
            assert!(files.read(cx).row_menu.is_none());
        })
        .unwrap();
        // Pinch, scroll and keys zoom in the page; it reports each new level. Junk is ignored.
        cx.update(|cx| {
            let surface = files.read(cx).mermaid.as_ref().unwrap().surface.clone();
            surface.update(cx, |_, cx| {
                for zoom in [serde_json::json!(120), serde_json::json!("lots")] {
                    cx.emit(SurfaceEvent::Message(serde_json::json!({"zoom": zoom})));
                }
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Zoom 120%").is_some());
            window.click("files.preview-render", cx);
            window.render_frame(cx);
            assert!(window.try_find("files-mermaid-zoom").is_none());
            assert!(window.try_find("files-mermaid-title").is_none());
            assert!(window.try_find_by_label("Preview Mermaid").is_some());
        })
        .unwrap();
    }

    /// From the menu, Annotations opens the same queue, under the bar and inside the panel.
    #[gpui_kit::test]
    fn annotations_open_their_queue_from_the_menu(cx: &mut TestAppContext) {
        let path = "docs/flows/tool/sync.mmd";
        let (window, files) = open_panel_with(cx, path, CHART, at_width(280.0));
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        draw_chart(cx, window, &files, 88);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("files-preview-more-btn", cx);
            window.click("files-row-menu-annotations", cx);
            window.render_frame(cx);
            assert!(files.read(cx).annotations.queue_open);
            let view = window.find("file-preview-viewport").bounds();
            let queue = window.find("annotations-queue-popover").bounds();
            assert_eq!(queue.top(), view.top());
            assert_eq!(queue.right(), view.right() - px(4.0));
            assert_eq!(queue.left(), view.left() + px(4.0));
        })
        .unwrap();
    }
}
