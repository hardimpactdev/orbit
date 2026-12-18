//! Thread sidebar views and shared project favicon/monogram helpers.

pub(crate) mod drafts;
pub(crate) mod hover_card;
pub(crate) mod hover_card_state;
pub(crate) mod row_status;
pub(crate) mod submenu_placement;
#[cfg(test)]
mod submenu_shots;
pub(crate) mod thread_list;
pub(crate) mod thread_menu;
pub(crate) mod tree;

use conn_contract::{ProjectIconColor, ProjectProjectIcon};
use conn_state::{HubProject, HubProjectIcon, OrbitFiling, ProjectShell, ShellState};
use conn_theme::{Rgba, Tokens, color_mix_srgb};
use gpui_kit::{Div, ParentElement as _, Styled as _, div, px};

use crate::icons;
use crate::theme::{hsla, hsla_alpha};

/// Conn's canonical 18-color project identity palette order
/// (`packages/shared/src/projectIdentity.ts`: `ProjectIconColor.literals`).
const PROJECT_COLOR_ORDER: [ProjectIconColor; 18] = [
    ProjectIconColor::Gray,
    ProjectIconColor::Red,
    ProjectIconColor::Orange,
    ProjectIconColor::Amber,
    ProjectIconColor::Yellow,
    ProjectIconColor::Lime,
    ProjectIconColor::Green,
    ProjectIconColor::Emerald,
    ProjectIconColor::Teal,
    ProjectIconColor::Cyan,
    ProjectIconColor::Sky,
    ProjectIconColor::Blue,
    ProjectIconColor::Indigo,
    ProjectIconColor::Violet,
    ProjectIconColor::Purple,
    ProjectIconColor::Fuchsia,
    ProjectIconColor::Pink,
    ProjectIconColor::Rose,
];

/// Derives Conn's 2-character uppercase project monogram (`projectIdentity.ts`).
///
/// Mirrors `projectMonogram` in `packages/shared/src/projectIdentity.ts`:
/// - Splits into alphanumeric words; returns `"PR"` if none.
/// - Takes the first character of the first word, plus:
///   1. the first digit in the rest of the first word (e.g. `"t3code"` -> `"T3"`), or
///   2. the first character of the last word when there are multiple words
///      (e.g. `"conn-gpui"` -> `"CG"`), or
///   3. the last character of the single word (e.g. `"render"` -> `"RR"`).
#[must_use]
pub(crate) fn project_monogram(project_name: &str) -> String {
    let words: Vec<&str> = project_name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();

    let Some(first_word) = words.first() else {
        return "PR".to_owned();
    };

    let mut glyphs = first_word.chars();
    let Some(first) = glyphs.next() else {
        return "PR".to_owned();
    };

    let rest: Vec<char> = glyphs.collect();
    let second = rest
        .iter()
        .copied()
        .find(|c| c.is_numeric())
        .or_else(|| {
            if words.len() > 1 {
                words.last().and_then(|w| w.chars().next())
            } else {
                rest.last().copied()
            }
        })
        .unwrap_or(first);

    let mut out = String::with_capacity(2);
    for ch in first.to_uppercase().chain(second.to_uppercase()).take(2) {
        out.push(ch);
    }
    out
}

/// Deterministically hashes `project_name` onto Conn's 18-color `ProjectIconColor`
/// palette (`packages/shared/src/projectIdentity.ts`).
#[must_use]
pub(crate) fn project_identity_color(project_name: &str) -> ProjectIconColor {
    let trimmed = project_name.trim().to_ascii_lowercase();
    let seed = if trimmed.is_empty() {
        "project"
    } else {
        trimmed.as_str()
    };

    let mut index: usize = 0;
    for ch in seed.chars() {
        index = (index.wrapping_mul(31).wrapping_add(ch as usize)) % PROJECT_COLOR_ORDER.len();
    }
    PROJECT_COLOR_ORDER[index]
}

/// Maps a [`ProjectIconColor`] to a theme-derived [`Rgba`] using only
/// `conn_theme::Tokens` (and sRGB mixes between them; zero hex literals).
#[must_use]
pub(crate) fn project_icon_color(color: ProjectIconColor, tokens: &Tokens) -> Rgba {
    match color {
        ProjectIconColor::Gray => tokens.sidebar_muted_foreground,
        ProjectIconColor::Red => tokens.destructive,
        ProjectIconColor::Rose => color_mix_srgb(tokens.destructive, 0.78, tokens.foreground),
        ProjectIconColor::Pink => color_mix_srgb(tokens.destructive, 0.70, tokens.info_foreground),
        ProjectIconColor::Orange => color_mix_srgb(tokens.warning, 0.65, tokens.destructive),
        ProjectIconColor::Amber => tokens.warning,
        ProjectIconColor::Yellow => tokens.warning_foreground,
        ProjectIconColor::Lime => {
            color_mix_srgb(tokens.success_foreground, 0.60, tokens.warning_foreground)
        }
        ProjectIconColor::Green | ProjectIconColor::Emerald => tokens.success_foreground,
        ProjectIconColor::Teal => {
            color_mix_srgb(tokens.success_foreground, 0.55, tokens.info_foreground)
        }
        ProjectIconColor::Cyan => {
            color_mix_srgb(tokens.info_foreground, 0.65, tokens.success_foreground)
        }
        ProjectIconColor::Sky | ProjectIconColor::Blue => tokens.info_foreground,
        ProjectIconColor::Indigo => {
            color_mix_srgb(tokens.info_foreground, 0.72, tokens.destructive)
        }
        ProjectIconColor::Violet | ProjectIconColor::Purple => {
            color_mix_srgb(tokens.info_foreground, 0.52, tokens.destructive)
        }
        ProjectIconColor::Fuchsia => {
            color_mix_srgb(tokens.destructive, 0.60, tokens.info_foreground)
        }
    }
}

/// Deterministically picks a theme-derived accent color for a project's monogram badge.
#[must_use]
pub(crate) fn project_monogram_color(project_name: &str, tokens: &Tokens) -> Rgba {
    project_icon_color(project_identity_color(project_name), tokens)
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

/// Renders Conn's automatic project monogram for a project name (`ProjectMonogram.tsx`).
#[must_use]
pub(crate) fn render_project_monogram(project_name: &str, size_px: f32, tokens: &Tokens) -> Div {
    let text = project_monogram(project_name);
    let accent = project_monogram_color(project_name, tokens);
    render_project_monogram_badge(&text, accent, size_px)
}

/// One project icon face, from a Conn project or an Orbit Project.
#[derive(Clone, Copy)]
enum IconFace<'a> {
    Monogram(&'a str, ProjectIconColor),
    Lucide(&'a str, ProjectIconColor),
    Emoji(&'a str),
}

fn render_icon_face(face: IconFace<'_>, size_px: f32, tokens: &Tokens) -> Div {
    match face {
        IconFace::Monogram(text, color) => {
            render_project_monogram_badge(text, project_icon_color(color, tokens), size_px)
        }
        IconFace::Lucide(name, color) => {
            let accent = project_icon_color(color, tokens);
            let path = icons::project_lucide_concept(name);
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(size_px))
                .flex_shrink_0()
                .child(icons::concept(path, size_px, hsla(accent)))
        }
        IconFace::Emoji(emoji) => {
            let font_size_px = (size_px * 0.80).max(10.0);
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(size_px))
                .flex_shrink_0()
                .text_size(px(font_size_px))
                .line_height(px(size_px))
                .child(emoji.to_owned())
        }
    }
}

/// Renders Conn's `ProjectFavicon` (`ProjectFavicon.tsx`): respects explicit
/// `project_icon` overrides (monogram, Lucide/superhero icon, emoji) and falls
/// back to the automatic monogram derived from `project.title`.
#[must_use]
pub(crate) fn render_project_favicon(project: &ProjectShell, size_px: f32, tokens: &Tokens) -> Div {
    let face = match &project.project_icon {
        Some(Some(ProjectProjectIcon::Monogram(m))) => Some(IconFace::Monogram(&m.text, m.color)),
        Some(Some(ProjectProjectIcon::Lucide(l))) => Some(IconFace::Lucide(&l.name, l.color)),
        Some(Some(ProjectProjectIcon::Emoji(e))) => Some(IconFace::Emoji(&e.emoji)),
        _ => None,
    };
    match face {
        Some(face) => render_icon_face(face, size_px, tokens),
        None => render_project_monogram(&project.title, size_px, tokens),
    }
}

/// Renders an Orbit Project's icon from the Hub, else the monogram of its name. Kept apart from
/// [`render_project_favicon`]: a Conn project's own icon never stands in for an Orbit Project.
#[must_use]
pub(crate) fn render_hub_project_icon(project: &HubProject, size_px: f32, tokens: &Tokens) -> Div {
    let face = match &project.icon {
        Some(HubProjectIcon::Monogram { text, color }) => IconFace::Monogram(text, *color),
        Some(HubProjectIcon::Lucide { name, color }) => IconFace::Lucide(name, *color),
        Some(HubProjectIcon::Emoji(emoji)) => IconFace::Emoji(emoji),
        None => return render_project_monogram(project.label(), size_px, tokens),
    };
    render_icon_face(face, size_px, tokens)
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

    /// The project's icon: the Hub's Orbit Project icon or its name's monogram, the Conn
    /// project's icon, else the "No project" monogram.
    #[must_use]
    pub(crate) fn favicon(&self, size_px: f32, tokens: &Tokens) -> Div {
        match self {
            Self::Conn(project) => render_project_favicon(project, size_px, tokens),
            Self::Orbit(OrbitFiling::Hub(project)) => {
                render_hub_project_icon(project, size_px, tokens)
            }
            Self::Orbit(_) | Self::None => render_project_monogram(self.name(), size_px, tokens),
        }
    }
}

#[cfg(test)]
mod tests {
    use conn_contract::ProjectIconColor;

    use super::{project_identity_color, project_monogram};

    #[test]
    fn project_monogram_matches_conn_identity_rules() {
        assert_eq!(project_monogram("render"), "RR");
        assert_eq!(project_monogram("conn"), "CN");
        assert_eq!(project_monogram("conn-gpui"), "CG");
        assert_eq!(project_monogram("conn-server"), "CS");
        assert_eq!(project_monogram("hello-rust"), "HR");
        assert_eq!(project_monogram("orbit"), "OT");
        assert_eq!(project_monogram("t3code"), "T3");
        assert_eq!(project_monogram("a"), "AA");
        assert_eq!(project_monogram("   "), "PR");
    }

    #[test]
    fn project_identity_color_matches_conn_hash() {
        assert_eq!(project_identity_color("conn"), ProjectIconColor::Yellow);
    }
}
