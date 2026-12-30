//! The Hub Project icon editor: a popover on a Hub Project's row in the sidebar's project filter
//! menu that sets the Project's shared icon to a Lucide icon, an emoji or a monogram, or clears
//! it.
//!
//! The draft previews through the shared rules ([`project_icon_face`]), so what the popover shows
//! is what every surface draws once the Hub confirms it, a cleared icon included (the label's
//! monogram). A write is a compare-and-set on the `icon_revision` the Hub's live `project-sync`
//! snapshot confirmed when the editor opened: never `0` by default. An editor opened on cached
//! identity waits for a live read before it may save. A `409 project.icon_revision_conflict`
//! refreshes from the Hub, shows its current icon and adopts its revision, and keeps the
//! user's draft: only another deliberate Save writes again.

use conn_desktop::orbit::monogram::{
    PROJECT_COLOR_ORDER, project_identity_color, project_label, project_monogram,
};
use conn_desktop::orbit::projects::{OrbitProjectIcon, ProjectIconColor};
use conn_desktop::orbit::{ProjectIconFace, project_icon_face};
use conn_state::HubProject;
use conn_theme::{ShellGeometry, Tokens};
use gpui_kit::TestSupportExt as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement as _, MouseButton, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};

use crate::a11y::ConnA11yExt as _;
use crate::app::ConnMacApp;
use crate::panels::chrome::FloatingSurfaceExt as _;
use crate::sidebar::thread_list::LIST_INSET_PX;
use crate::sidebar::{hub_icon_to_orbit, project_icon_color, render_icon_face};
use crate::theme::{hsla, hsla_alpha};

/// The Lucide icons the editor offers: every name the sidebar draws with its own glyph.
pub(crate) const LUCIDE_CHOICES: [&str; 21] = [
    "rocket",
    "code",
    "terminal",
    "server",
    "database",
    "smartphone",
    "globe",
    "book",
    "flask-conical",
    "palette",
    "users",
    "building",
    "house",
    "star",
    "heart",
    "zap",
    "coffee",
    "briefcase",
    "lightbulb",
    "folder-code",
    "folder-git",
];

/// The emoji the editor offers; each is one grapheme, as the Hub requires.
pub(crate) const EMOJI_CHOICES: [&str; 16] = [
    "🚀", "💡", "🖥", "📱", "🧪", "🎨", "📚", "⚡", "☕", "🔥", "🌍", "🛠", "📦", "🤖", "🎯", "🐙",
];

/// Which kind of icon the editor's grid picks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IconTab {
    Lucide,
    Emoji,
    Monogram,
}

impl IconTab {
    const ALL: [Self; 3] = [Self::Lucide, Self::Emoji, Self::Monogram];

    fn key(self) -> &'static str {
        match self {
            Self::Lucide => "lucide",
            Self::Emoji => "emoji",
            Self::Monogram => "monogram",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Lucide => "Icon",
            Self::Emoji => "Emoji",
            Self::Monogram => "Monogram",
        }
    }
}

/// Where an edit stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IconEditorStatus {
    /// Picking; Save writes when the draft differs from the Hub's icon.
    Editing,
    /// Opened on cached identity (or the Hub named no revision): waiting for a live read.
    AwaitingLive,
    /// The write is in flight.
    Saving,
    /// The Hub refused the write (`409`): reading its current icon.
    Conflict,
    /// The Hub's current icon and revision are in after a `409`; only another Save writes.
    Refreshed,
    /// The write or the refresh failed; Save tries again.
    Failed(String),
    /// The Project is no longer in the Hub's snapshot.
    Gone,
}

impl IconEditorStatus {
    /// The line the popover shows under the preview, if any.
    fn message(&self) -> Option<String> {
        match self {
            Self::Editing => None,
            Self::AwaitingLive => Some("Reading this Project from Orbit…".to_owned()),
            Self::Saving => Some("Saving…".to_owned()),
            Self::Conflict => Some("The icon changed in Orbit. Refreshing…".to_owned()),
            Self::Refreshed => {
                Some("The icon changed in Orbit. Review it, then save again.".to_owned())
            }
            Self::Failed(message) => Some(message.clone()),
            Self::Gone => Some("This Project is no longer in Orbit.".to_owned()),
        }
    }
}

/// One open edit of a Hub Project's icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectIconEditor {
    pub(crate) project_id: i64,
    pub(crate) slug: String,
    pub(crate) name: String,
    /// The Hub's icon as last confirmed: when the editor opened, or after a refresh.
    pub(crate) hub_icon: Option<OrbitProjectIcon>,
    /// The `icon_revision` the Hub confirmed with [`Self::hub_icon`] in a live read; `None`
    /// until one did. The write's `expected_icon_revision`.
    pub(crate) expected_revision: Option<i64>,
    /// What Save writes: `None` clears the icon.
    pub(crate) draft: Option<OrbitProjectIcon>,
    pub(crate) tab: IconTab,
    /// The color a Lucide icon or a monogram is drawn in.
    pub(crate) color: ProjectIconColor,
    pub(crate) status: IconEditorStatus,
    /// The app-wide number of the last write started from this editor (`0`: none); an answer
    /// for any other write is dropped.
    pub(crate) request: u64,
}

impl ProjectIconEditor {
    /// Opens on `project` as the Hub's snapshot holds it. Only a live snapshot's revision may
    /// be written against; a cached one waits for the next live read.
    #[must_use]
    pub(crate) fn open(project: &HubProject, live: bool) -> Self {
        let hub_icon = project.icon.as_ref().map(hub_icon_to_orbit);
        let label = project_label(&project.name, &project.slug).to_owned();
        let (tab, color) = match &hub_icon {
            Some(OrbitProjectIcon::Lucide { color, .. }) => (IconTab::Lucide, *color),
            Some(OrbitProjectIcon::Emoji { .. }) => {
                (IconTab::Emoji, project_identity_color(&label))
            }
            Some(OrbitProjectIcon::Monogram { color, .. }) => (IconTab::Monogram, *color),
            None => (IconTab::Lucide, project_identity_color(&label)),
        };
        let expected_revision = project.icon_revision.filter(|_| live);
        Self {
            project_id: project.id,
            slug: project.slug.clone(),
            name: project.name.clone(),
            draft: hub_icon.clone(),
            hub_icon,
            expected_revision,
            tab,
            color,
            status: if expected_revision.is_some() {
                IconEditorStatus::Editing
            } else {
                IconEditorStatus::AwaitingLive
            },
            request: 0,
        }
    }

    /// The Project's name, else its slug.
    #[must_use]
    pub(crate) fn label(&self) -> &str {
        project_label(&self.name, &self.slug)
    }

    /// The draft's face under the shared rules: a cleared draft shows the label's monogram.
    #[must_use]
    pub(crate) fn preview(&self) -> ProjectIconFace {
        project_icon_face(&self.name, &self.slug, self.draft.as_ref())
    }

    /// The monogram a monogram icon writes: the shared rules' monogram of the label.
    #[must_use]
    pub(crate) fn monogram_text(&self) -> String {
        match &self.hub_icon {
            Some(OrbitProjectIcon::Monogram { text, .. }) => text.clone(),
            _ => project_monogram(self.label()),
        }
    }

    pub(crate) fn select_tab(&mut self, tab: IconTab) {
        self.tab = tab;
    }

    pub(crate) fn pick_lucide(&mut self, name: &str) {
        self.tab = IconTab::Lucide;
        self.draft = Some(OrbitProjectIcon::Lucide {
            name: name.to_owned(),
            color: self.color,
        });
    }

    pub(crate) fn pick_emoji(&mut self, emoji: &str) {
        self.tab = IconTab::Emoji;
        self.draft = Some(OrbitProjectIcon::Emoji {
            emoji: emoji.to_owned(),
        });
    }

    pub(crate) fn pick_monogram(&mut self) {
        self.tab = IconTab::Monogram;
        self.draft = Some(OrbitProjectIcon::Monogram {
            text: self.monogram_text(),
            color: self.color,
        });
    }

    /// Recolors a Lucide or monogram draft; an emoji has no color.
    pub(crate) fn pick_color(&mut self, color: ProjectIconColor) {
        self.color = color;
        match &mut self.draft {
            Some(
                OrbitProjectIcon::Lucide { color: c, .. }
                | OrbitProjectIcon::Monogram { color: c, .. },
            ) => *c = color,
            Some(OrbitProjectIcon::Emoji { .. }) | None => {}
        }
    }

    /// Chooses no icon: the Project shows its label's monogram everywhere.
    pub(crate) fn clear(&mut self) {
        self.draft = None;
    }

    /// Whether Save writes now: a changed draft, a live revision and nothing in flight.
    #[must_use]
    pub(crate) fn can_save(&self) -> bool {
        self.expected_revision.is_some()
            && self.draft != self.hub_icon
            && matches!(
                self.status,
                IconEditorStatus::Editing
                    | IconEditorStatus::Refreshed
                    | IconEditorStatus::Failed(_)
            )
    }

    /// A live read answered with `project` (`None`: no longer in the snapshot). Adopts its icon
    /// and revision while the editor waits for one (opened on cached identity, or after a
    /// `409`); otherwise keeps the revision it opened on, so a write still names what the user
    /// saw. The draft stays either way.
    pub(crate) fn adopt_live(&mut self, project: Option<&HubProject>) {
        let Some(project) = project else {
            self.status = IconEditorStatus::Gone;
            return;
        };
        let next = match self.status {
            IconEditorStatus::AwaitingLive => IconEditorStatus::Editing,
            IconEditorStatus::Conflict => IconEditorStatus::Refreshed,
            _ => return,
        };
        let Some(revision) = project.icon_revision else {
            return;
        };
        self.hub_icon = project.icon.as_ref().map(hub_icon_to_orbit);
        self.expected_revision = Some(revision);
        self.status = next;
    }
}

/// The name a color goes by in the Hub's wire format (`teal`).
fn color_name(color: ProjectIconColor) -> String {
    serde_json::to_value(color)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

const TILE_PX: f32 = 26.0;

/// Renders the popover for `editor`, spanning the sidebar under its search row, so it stays
/// inside the window at any sidebar width.
pub(crate) fn render_project_icon_editor(
    editor: &ProjectIconEditor,
    tokens: &Tokens,
    geometry: &ShellGeometry,
    cx: &mut Context<'_, ConnMacApp>,
) -> gpui_kit::AnyElement {
    let fg = hsla(tokens.popover_foreground);
    let muted = hsla(tokens.muted_foreground);
    let hover_bg = hsla(tokens.shell_highlight);
    let selected_bg = hsla_alpha(tokens.ring, 0.22);
    let border = hsla(tokens.shell_inner_border);
    let label = editor.label().to_owned();

    let tile = |id: String, a11y_label: String, selected: bool| {
        div()
            .id(gpui_kit::ElementId::Name(id.clone().into()))
            .test_support()
            .a11y_button(id, a11y_label)
            .flex()
            .items_center()
            .justify_center()
            .size(px(TILE_PX))
            .rounded(px(6.0))
            .cursor_pointer()
            .when(selected, |el| el.bg(selected_bg))
            .hover(move |s| s.bg(hover_bg))
    };

    let preview = div()
        .id("sidebar-project-icon-preview")
        .test_support()
        .a11y_group(
            "sidebar.project-icon.preview",
            format!("Icon preview for {label}"),
        )
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(render_icon_face(&editor.preview(), 28.0, tokens))
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .child(div().truncate().text_color(fg).child(label.clone()))
                .child(div().text_color(muted).child("Project icon")),
        );

    let mut tabs = div().flex().flex_row().gap(px(2.0));
    for tab in IconTab::ALL {
        let selected = editor.tab == tab;
        tabs = tabs.child(
            div()
                .id(("sidebar-project-icon-tab", tab as usize))
                .test_support()
                .a11y_tab(
                    format!("sidebar.project-icon.tab.{}", tab.key()),
                    format!("{} tab", tab.label()),
                    selected,
                )
                .px(px(8.0))
                .h(px(24.0))
                .flex()
                .items_center()
                .rounded(px(6.0))
                .cursor_pointer()
                .text_color(if selected { fg } else { muted })
                .when(selected, |el| el.bg(selected_bg))
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |app, _, _, cx| {
                    cx.stop_propagation();
                    app.edit_project_icon(|editor| editor.select_tab(tab), cx);
                }))
                .child(tab.label()),
        );
    }

    let accent = project_icon_color(editor.color, tokens);
    let mut grid = div().flex().flex_row().flex_wrap().gap(px(2.0));
    match editor.tab {
        IconTab::Lucide => {
            for name in LUCIDE_CHOICES {
                let selected = matches!(
                    &editor.draft,
                    Some(OrbitProjectIcon::Lucide { name: n, .. }) if n == name
                );
                grid = grid.child(
                    tile(
                        format!("sidebar.project-icon.lucide.{name}"),
                        format!("Icon {name}"),
                        selected,
                    )
                    .on_click(cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        app.edit_project_icon(|editor| editor.pick_lucide(name), cx);
                    }))
                    .child(crate::icons::concept(
                        crate::icons::project_lucide_concept(name),
                        16.0,
                        hsla(accent),
                    )),
                );
            }
        }
        IconTab::Emoji => {
            for (idx, emoji) in EMOJI_CHOICES.into_iter().enumerate() {
                let selected = matches!(
                    &editor.draft,
                    Some(OrbitProjectIcon::Emoji { emoji: e }) if e == emoji
                );
                grid = grid.child(
                    tile(
                        format!("sidebar.project-icon.emoji.{idx}"),
                        format!("Emoji {emoji}"),
                        selected,
                    )
                    .on_click(cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        app.edit_project_icon(|editor| editor.pick_emoji(emoji), cx);
                    }))
                    .text_size(px(15.0))
                    .child(emoji),
                );
            }
        }
        IconTab::Monogram => {
            let text = editor.monogram_text();
            let selected = matches!(&editor.draft, Some(OrbitProjectIcon::Monogram { .. }));
            grid = grid.child(
                tile(
                    "sidebar.project-icon.monogram".to_owned(),
                    format!("Monogram {text}"),
                    selected,
                )
                .on_click(cx.listener(|app, _, _, cx| {
                    cx.stop_propagation();
                    app.edit_project_icon(ProjectIconEditor::pick_monogram, cx);
                }))
                .child(crate::sidebar::render_project_monogram_badge(
                    &text, accent, 18.0,
                )),
            );
        }
    }

    let colors = (editor.tab != IconTab::Emoji).then(|| {
        let mut row = div().flex().flex_row().flex_wrap().gap(px(4.0));
        for color in PROJECT_COLOR_ORDER {
            let name = color_name(color);
            let selected = editor.color == color;
            row = row.child(
                div()
                    .id(gpui_kit::ElementId::Name(
                        format!("sidebar.project-icon.color.{name}").into(),
                    ))
                    .test_support()
                    .a11y_button(
                        format!("sidebar.project-icon.color.{name}"),
                        format!("Color {name}"),
                    )
                    .size(px(14.0))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(hsla(project_icon_color(color, tokens)))
                    .when(selected, |el| el.border_2().border_color(fg))
                    .on_click(cx.listener(move |app, _, _, cx| {
                        cx.stop_propagation();
                        app.edit_project_icon(|editor| editor.pick_color(color), cx);
                    })),
            );
        }
        row
    });

    let status = editor.status.message().map(|message| {
        div()
            .id("sidebar-project-icon-status")
            .test_support()
            .a11y_group("sidebar.project-icon.status", message.clone())
            .text_color(match editor.status {
                IconEditorStatus::Failed(_) | IconEditorStatus::Gone => hsla(tokens.destructive),
                _ => muted,
            })
            .child(message)
    });

    let can_save = editor.can_save();
    let button = |id: &'static str, ax: &'static str, label: &'static str, text: &'static str| {
        div()
            .id(id)
            .test_support()
            .a11y_button(ax, label)
            .px(px(8.0))
            .h(px(24.0))
            .flex()
            .items_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(text)
    };
    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(
            button(
                "sidebar-project-icon-clear",
                "sidebar.project-icon.clear",
                "Clear icon",
                "Clear",
            )
            .text_color(muted)
            .when(editor.draft.is_none(), |el| el.bg(selected_bg))
            .on_click(cx.listener(|app, _, _, cx| {
                cx.stop_propagation();
                app.edit_project_icon(ProjectIconEditor::clear, cx);
            })),
        )
        .child(div().flex_1())
        .child(
            button(
                "sidebar-project-icon-cancel",
                "sidebar.project-icon.cancel",
                "Cancel icon edit",
                "Cancel",
            )
            .text_color(muted)
            .on_click(cx.listener(|app, _, _, cx| {
                cx.stop_propagation();
                app.close_project_icon_editor(cx);
            })),
        )
        .child(
            button(
                "sidebar-project-icon-save",
                "sidebar.project-icon.save",
                "Save icon",
                "Save",
            )
            .text_color(if can_save { fg } else { muted })
            .when(!can_save, |el| el.opacity(0.5).cursor_default())
            .on_click(cx.listener(|app, _, _, cx| {
                cx.stop_propagation();
                app.save_project_icon(cx);
            })),
        );

    let popover = div()
        .id("sidebar-project-icon-editor")
        .test_support()
        .a11y_group("sidebar.project-icon", format!("Edit icon for {label}"))
        .absolute()
        .top_full()
        .left(px(LIST_INSET_PX))
        .right(px(LIST_INSET_PX))
        .rounded(px(10.0))
        .bg(hsla(tokens.popover))
        .border_1()
        .border_color(border)
        .shadow_md()
        .p(px(8.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .text_size(px(geometry.ui_font_size_px))
        .line_height(px(geometry.ui_line_height_px))
        .text_color(fg)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .floating_surface()
        .dismissed_by_press_on_sheet({
            let app = cx.entity();
            move |_, cx| app.update(cx, |app, cx| app.close_project_icon_editor(cx))
        })
        .child(preview)
        .child(tabs)
        .child(grid)
        .children(colors)
        .children(status)
        .child(footer);

    conn_ui::overlay::deferred(popover)
        .with_priority(conn_ui::chrome::MENU_LAYER_PRIORITY)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use conn_state::HubProjectIcon;

    use super::*;

    fn project(icon: Option<HubProjectIcon>, revision: Option<i64>) -> HubProject {
        HubProject {
            id: 85,
            slug: "mini".to_owned(),
            name: "Mac mini".to_owned(),
            icon,
            icon_revision: revision,
        }
    }

    #[test]
    fn an_editor_writes_only_against_a_live_confirmed_revision() {
        let live = ProjectIconEditor::open(&project(None, Some(4)), true);
        assert_eq!(live.expected_revision, Some(4));
        assert_eq!(live.status, IconEditorStatus::Editing);
        assert!(!live.can_save(), "nothing changed yet");

        let mut cached = ProjectIconEditor::open(&project(None, Some(4)), false);
        assert_eq!(
            cached.expected_revision, None,
            "a cached revision is not live"
        );
        cached.pick_emoji("🚀");
        assert!(!cached.can_save());
        cached.adopt_live(Some(&project(None, Some(5))));
        assert_eq!(cached.expected_revision, Some(5));
        assert!(cached.can_save());

        let mut unknown = ProjectIconEditor::open(&project(None, None), true);
        unknown.pick_emoji("🚀");
        assert_eq!(unknown.expected_revision, None, "never defaulted to 0");
        assert!(!unknown.can_save());
    }

    #[test]
    fn picks_preview_through_the_shared_rules_and_clear_falls_back_to_the_monogram() {
        let icon = HubProjectIcon::Emoji("🖥".to_owned());
        let mut editor = ProjectIconEditor::open(&project(Some(icon), Some(2)), true);
        assert_eq!(editor.tab, IconTab::Emoji);
        editor.pick_lucide("rocket");
        editor.pick_color(ProjectIconColor::Teal);
        assert_eq!(
            editor.preview(),
            ProjectIconFace::Lucide {
                name: "rocket".to_owned(),
                color: ProjectIconColor::Teal
            }
        );
        editor.pick_monogram();
        assert_eq!(
            editor.draft,
            Some(OrbitProjectIcon::Monogram {
                text: project_monogram("Mac mini"),
                color: ProjectIconColor::Teal
            })
        );
        editor.clear();
        assert_eq!(
            editor.preview(),
            project_icon_face("Mac mini", "mini", None)
        );
        assert!(editor.can_save());
    }

    #[test]
    fn a_conflict_adopts_the_refreshed_icon_and_keeps_the_draft() {
        let mut editor = ProjectIconEditor::open(&project(None, Some(1)), true);
        editor.pick_emoji("🚀");
        editor.status = IconEditorStatus::Conflict;
        assert!(!editor.can_save());
        let theirs = HubProjectIcon::Emoji("🔥".to_owned());
        editor.adopt_live(Some(&project(Some(theirs), Some(3))));
        assert_eq!(editor.status, IconEditorStatus::Refreshed);
        assert_eq!(editor.expected_revision, Some(3));
        assert_eq!(
            editor.hub_icon,
            Some(OrbitProjectIcon::Emoji {
                emoji: "🔥".to_owned()
            })
        );
        assert_eq!(
            editor.draft,
            Some(OrbitProjectIcon::Emoji {
                emoji: "🚀".to_owned()
            })
        );
        assert!(editor.can_save());

        // A later refresh while editing keeps the revision the user saw.
        editor.status = IconEditorStatus::Editing;
        editor.adopt_live(Some(&project(None, Some(9))));
        assert_eq!(editor.expected_revision, Some(3));
        editor.adopt_live(None);
        assert_eq!(editor.status, IconEditorStatus::Gone);
        assert!(!editor.can_save());
    }
}
