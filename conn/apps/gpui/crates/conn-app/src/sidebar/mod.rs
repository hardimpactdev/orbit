//! Thread sidebar views and shared project favicon/monogram helpers.

pub(crate) mod drafts;
pub(crate) mod hover_card;
pub(crate) mod hover_card_state;
pub(crate) mod project_icon_editor;
pub(crate) mod row_status;
pub(crate) mod submenu_placement;
#[cfg(test)]
mod submenu_shots;
pub(crate) mod thread_list;
pub(crate) mod thread_menu;
pub(crate) mod tree;

use conn_contract::{ProjectIconColor, ProjectProjectIcon};
use conn_desktop::orbit::projects::{OrbitProjectIcon, ProjectIconColor as OrbitIconColor};
use conn_desktop::orbit::{ProjectIconFace, project_icon_face};
use conn_state::{HubProject, HubProjectIcon, OrbitFiling, ProjectShell, ShellState};
use conn_theme::{Rgba, Tokens, color_mix_srgb};
use gpui_kit::{Div, ParentElement as _, Styled as _, div, px};

use crate::icons;
use crate::theme::{hsla, hsla_alpha};

/// Maps a Project icon color to a theme-derived [`Rgba`] using only `conn_theme::Tokens` (and
/// sRGB mixes between them; zero hex literals).
#[must_use]
pub(crate) fn project_icon_color(color: OrbitIconColor, tokens: &Tokens) -> Rgba {
    match color {
        OrbitIconColor::Gray => tokens.sidebar_muted_foreground,
        OrbitIconColor::Red => tokens.destructive,
        OrbitIconColor::Rose => color_mix_srgb(tokens.destructive, 0.78, tokens.foreground),
        OrbitIconColor::Pink => color_mix_srgb(tokens.destructive, 0.70, tokens.info_foreground),
        OrbitIconColor::Orange => color_mix_srgb(tokens.warning, 0.65, tokens.destructive),
        OrbitIconColor::Amber => tokens.warning,
        OrbitIconColor::Yellow => tokens.warning_foreground,
        OrbitIconColor::Lime => {
            color_mix_srgb(tokens.success_foreground, 0.60, tokens.warning_foreground)
        }
        OrbitIconColor::Green | OrbitIconColor::Emerald => tokens.success_foreground,
        OrbitIconColor::Teal => {
            color_mix_srgb(tokens.success_foreground, 0.55, tokens.info_foreground)
        }
        OrbitIconColor::Cyan => {
            color_mix_srgb(tokens.info_foreground, 0.65, tokens.success_foreground)
        }
        OrbitIconColor::Sky | OrbitIconColor::Blue => tokens.info_foreground,
        OrbitIconColor::Indigo => color_mix_srgb(tokens.info_foreground, 0.72, tokens.destructive),
        OrbitIconColor::Violet | OrbitIconColor::Purple => {
            color_mix_srgb(tokens.info_foreground, 0.52, tokens.destructive)
        }
        OrbitIconColor::Fuchsia => color_mix_srgb(tokens.destructive, 0.60, tokens.info_foreground),
    }
}

/// Conn's wire color as the shared rules' color; both name the same 18 colors.
fn orbit_color(color: ProjectIconColor) -> OrbitIconColor {
    match color {
        ProjectIconColor::Gray => OrbitIconColor::Gray,
        ProjectIconColor::Red => OrbitIconColor::Red,
        ProjectIconColor::Orange => OrbitIconColor::Orange,
        ProjectIconColor::Amber => OrbitIconColor::Amber,
        ProjectIconColor::Yellow => OrbitIconColor::Yellow,
        ProjectIconColor::Lime => OrbitIconColor::Lime,
        ProjectIconColor::Green => OrbitIconColor::Green,
        ProjectIconColor::Emerald => OrbitIconColor::Emerald,
        ProjectIconColor::Teal => OrbitIconColor::Teal,
        ProjectIconColor::Cyan => OrbitIconColor::Cyan,
        ProjectIconColor::Sky => OrbitIconColor::Sky,
        ProjectIconColor::Blue => OrbitIconColor::Blue,
        ProjectIconColor::Indigo => OrbitIconColor::Indigo,
        ProjectIconColor::Violet => OrbitIconColor::Violet,
        ProjectIconColor::Purple => OrbitIconColor::Purple,
        ProjectIconColor::Fuchsia => OrbitIconColor::Fuchsia,
        ProjectIconColor::Pink => OrbitIconColor::Pink,
        ProjectIconColor::Rose => OrbitIconColor::Rose,
    }
}

/// A Hub Project's icon in the shared rules' (and the Gateway write's) type.
#[must_use]
pub(crate) fn hub_icon_to_orbit(icon: &HubProjectIcon) -> OrbitProjectIcon {
    match icon {
        HubProjectIcon::Lucide { name, color } => OrbitProjectIcon::Lucide {
            name: name.clone(),
            color: orbit_color(*color),
        },
        HubProjectIcon::Emoji(emoji) => OrbitProjectIcon::Emoji {
            emoji: emoji.clone(),
        },
        HubProjectIcon::Monogram { text, color } => OrbitProjectIcon::Monogram {
            text: text.clone(),
            color: orbit_color(*color),
        },
    }
}

/// The face an Orbit Project from the Hub shows: [`project_icon_face`] of its name, slug and
/// icon, so a cleared icon falls back to its label's monogram exactly as on iPhone.
#[must_use]
pub(crate) fn hub_project_face(project: &HubProject) -> ProjectIconFace {
    let icon = project.icon.as_ref().map(hub_icon_to_orbit);
    project_icon_face(&project.name, &project.slug, icon.as_ref())
}

/// The face a Conn project shows: its explicit `project_icon` override, else its title's
/// monogram ([`project_icon_face`]).
#[must_use]
pub(crate) fn conn_project_face(project: &ProjectShell) -> ProjectIconFace {
    let icon = match &project.project_icon {
        Some(Some(ProjectProjectIcon::Monogram(m))) => Some(OrbitProjectIcon::Monogram {
            text: m.text.clone(),
            color: orbit_color(m.color),
        }),
        Some(Some(ProjectProjectIcon::Lucide(l))) => Some(OrbitProjectIcon::Lucide {
            name: l.name.clone(),
            color: orbit_color(l.color),
        }),
        Some(Some(ProjectProjectIcon::Emoji(e))) => Some(OrbitProjectIcon::Emoji {
            emoji: e.emoji.clone(),
        }),
        _ => None,
    };
    project_icon_face(&project.title, "", icon.as_ref())
}

/// Renders Conn's tinted project monogram tile (`ProjectMonogram.tsx`).
///
/// Mirrors `ProjectMonogram.tsx`:
/// - `rounded-[25%]` corners
/// - `color-mix(in srgb, currentColor 14%, transparent)` background
/// - bold monospace 2-char uppercase text (`fontSize: 8.25` at `16px`)
#[must_use]
pub(crate) fn render_project_monogram_badge(text: &str, accent: Rgba, size_px: f32) -> Div {
    let radius_px = (size_px * 0.25).round().max(3.0);
    let font_size_px = (size_px * 0.52).max(7.5);

    div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(size_px))
        .flex_shrink_0()
        .rounded(px(radius_px))
        .bg(hsla_alpha(accent, 0.14))
        .text_color(hsla(accent))
        .font_family(crate::theme::MONO_FONT)
        .text_size(px(font_size_px))
        .line_height(px(size_px))
        .font_weight(gpui_kit::FontWeight::BOLD)
        .child(text.to_owned())
}

/// Renders the shared automatic monogram of a label that names no Project of its own (a
/// Station filing's slug, `No project`, `New`).
#[must_use]
pub(crate) fn render_project_monogram(label: &str, size_px: f32, tokens: &Tokens) -> Div {
    render_icon_face(&project_icon_face(label, "", None), size_px, tokens)
}

/// Renders one shared [`ProjectIconFace`] with native theme colors and Superhero SVG icons.
#[must_use]
pub(crate) fn render_icon_face(face: &ProjectIconFace, size_px: f32, tokens: &Tokens) -> Div {
    match face {
        ProjectIconFace::Monogram { text, color } => {
            render_project_monogram_badge(text, project_icon_color(*color, tokens), size_px)
        }
        ProjectIconFace::Lucide { name, color } => {
            let accent = project_icon_color(*color, tokens);
            let path = icons::project_lucide_concept(name);
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(size_px))
                .flex_shrink_0()
                .child(icons::concept(path, size_px, hsla(accent)))
        }
        ProjectIconFace::Emoji(emoji) => {
            let font_size_px = (size_px * 0.80).max(10.0);
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(size_px))
                .flex_shrink_0()
                .text_size(px(font_size_px))
                .line_height(px(size_px))
                .child(emoji.clone())
        }
    }
}

/// Renders Conn's `ProjectFavicon` (`ProjectFavicon.tsx`) for a Conn project.
#[must_use]
pub(crate) fn render_project_favicon(project: &ProjectShell, size_px: f32, tokens: &Tokens) -> Div {
    render_icon_face(&conn_project_face(project), size_px, tokens)
}

/// The project a thread shows, for its sidebar row, menu and hover card. One resolution, so they
/// cannot drift: an Orbit Project filing ([`ShellState::orbit_filing`], the Hub's wherever it
/// covers the thread's environment) wins over the Conn project.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ThreadProject<'a> {
    /// Filed under an Orbit Project, by the user or the Orbit Gateway librarian. Never
    /// [`OrbitFiling::None`].
    Orbit(OrbitFiling<'a>),
    /// A Conn project.
    Conn(&'a ProjectShell),
    None,
}

impl<'a> ThreadProject<'a> {
    /// What the sidebar shows for `thread` in `shell`, whose Conn project is `project`.
    #[must_use]
    pub(crate) fn of(
        shell: &'a ShellState,
        thread: &'a conn_state::ThreadShell,
        project: Option<&'a ProjectShell>,
    ) -> Self {
        match shell.orbit_filing(thread) {
            OrbitFiling::None => project.map_or(Self::None, Self::Conn),
            filing => Self::Orbit(filing),
        }
    }

    /// The project name, when the thread has a project.
    #[must_use]
    pub(crate) fn label(&self) -> Option<&'a str> {
        match self {
            Self::Orbit(filing) => filing.label(),
            Self::Conn(project) => Some(&project.title),
            Self::None => None,
        }
    }

    /// The project name the hover card shows.
    #[must_use]
    pub(crate) fn name(&self) -> &'a str {
        self.label().unwrap_or("No project")
    }

    /// The project's face ([`project_icon_face`]): the Hub's Orbit Project icon or its label's
    /// monogram, the Conn project's icon, else the "No project" monogram.
    #[must_use]
    pub(crate) fn face(&self) -> ProjectIconFace {
        match self {
            Self::Conn(project) => conn_project_face(project),
            Self::Orbit(OrbitFiling::Hub(project)) => hub_project_face(project),
            Self::Orbit(_) | Self::None => project_icon_face(self.name(), "", None),
        }
    }

    /// The project's icon, rendered from [`Self::face`].
    #[must_use]
    pub(crate) fn favicon(&self, size_px: f32, tokens: &Tokens) -> Div {
        render_icon_face(&self.face(), size_px, tokens)
    }
}

#[cfg(test)]
mod tests {
    use conn_contract::ProjectIconColor;
    use conn_desktop::orbit::projects::ProjectIconColor as OrbitIconColor;
    use conn_desktop::orbit::{ProjectIconFace, project_icon_face};
    use conn_state::{HubProject, HubProjectIcon};

    use super::{conn_project_face, hub_project_face};

    fn hub(name: &str, slug: &str, icon: Option<HubProjectIcon>) -> HubProject {
        HubProject {
            id: 7,
            slug: slug.to_owned(),
            name: name.to_owned(),
            icon,
            icon_revision: Some(1),
        }
    }

    /// A Hub Project's face is the shared rules' face for its name, slug and icon, so the Mac
    /// sidebar draws what iPhone draws.
    #[test]
    fn sidebar_renders_shared_hub_project_icon_face() {
        for (name, slug) in [
            ("conn-gpui", "cg"),
            ("", "t3code"),
            ("Ｃｏｎｎ", "conn"),
            ("   ", ""),
        ] {
            assert_eq!(
                hub_project_face(&hub(name, slug, None)),
                project_icon_face(name, slug, None),
                "{name:?}/{slug:?}"
            );
        }
        assert_eq!(
            hub_project_face(&hub("", "t3code", None)),
            ProjectIconFace::Monogram {
                text: "T3".to_owned(),
                color: conn_desktop::orbit::monogram::project_identity_color("t3code"),
            },
            "an unnamed Project falls back to its slug"
        );
        assert_eq!(
            hub_project_face(&hub(
                "Acme",
                "acme",
                Some(HubProjectIcon::Lucide {
                    name: "rocket".to_owned(),
                    color: ProjectIconColor::Teal,
                })
            )),
            ProjectIconFace::Lucide {
                name: "rocket".to_owned(),
                color: OrbitIconColor::Teal,
            }
        );
        assert_eq!(
            hub_project_face(&hub(
                "Acme",
                "acme",
                Some(HubProjectIcon::Emoji("🚀".to_owned()))
            )),
            ProjectIconFace::Emoji("🚀".to_owned())
        );
        assert_eq!(
            hub_project_face(&hub(
                "Acme",
                "acme",
                Some(HubProjectIcon::Monogram {
                    text: "AX".to_owned(),
                    color: ProjectIconColor::Rose,
                })
            )),
            ProjectIconFace::Monogram {
                text: "AX".to_owned(),
                color: OrbitIconColor::Rose,
            }
        );
    }

    #[test]
    fn conn_project_face_falls_back_to_the_shared_monogram() {
        let project: conn_state::ProjectShell = serde_json::from_value(serde_json::json!({
            "id": "p", "title": "conn", "workspaceRoot": "/w", "defaultModelSelection": null,
            "scripts": [], "createdAt": "x", "updatedAt": "x",
        }))
        .expect("project");
        assert_eq!(
            conn_project_face(&project),
            ProjectIconFace::Monogram {
                text: "CN".to_owned(),
                color: OrbitIconColor::Yellow,
            }
        );
    }
}
