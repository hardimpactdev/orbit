//! The layout primitives of the Devices pages, from the approved design (`tools/design-labs/lab-gpui`).
//!
//! One grid for every page: a 16 px gutter and a 576 px column, 12 px cards with a hairline and rows of a 32 px tile
//! and two lines of text. Status is a colored dot or icon with its text, never a fill. Surfaces mix from the theme's
//! sidebar and foreground, as the design's do.

use conn_theme::{Appearance, Tokens, color_mix_oklab};
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{
    self, PILL_RADIUS_PX, UI_LINE_HEIGHT_PX, UI_TEXT_PX, XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, FontWeight, Hsla, Role, SharedString, Stateful, Window, div,
    px,
};

use conn_client::device_hub::DevicePlatform;

use super::macs::{Status, Tone};

pub(super) const APPLE: &str = "brand/apple.svg";
const ANDROID: &str = "brand/android.svg";

pub(super) const fn platform_icon(platform: DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => APPLE,
        DevicePlatform::Android => ANDROID,
    }
}

const GUTTER_PX: f32 = 16.0;
const COLUMN_PX: f32 = 576.0;
const PAD_PX: f32 = 12.0;
const TILE_PX: f32 = 32.0;
const CARD_RADIUS_PX: f32 = 12.0;
/// Where a row's text starts: past the padding, the tile and its gap.
pub(super) const TEXT_X_PX: f32 = PAD_PX + TILE_PX + 12.0;

/// The theme's colors for these pages.
#[derive(Clone, Copy, Debug)]
pub(super) struct Palette {
    pub(super) card: conn_theme::Rgba,
    card_border: conn_theme::Rgba,
    divider: conn_theme::Rgba,
    pub(super) control: conn_theme::Rgba,
    control_hover: conn_theme::Rgba,
    control_border: conn_theme::Rgba,
    highlight: conn_theme::Rgba,
    pub(super) text: conn_theme::Rgba,
    pub(super) muted: conn_theme::Rgba,
    pub(super) primary: conn_theme::Rgba,
    pub(super) primary_text: conn_theme::Rgba,
    success: conn_theme::Rgba,
    warning: conn_theme::Rgba,
    error: conn_theme::Rgba,
    switch_on: conn_theme::Rgba,
    switch_off: conn_theme::Rgba,
    thumb: conn_theme::Rgba,
}

impl Palette {
    pub(super) fn of(tokens: &Tokens) -> Self {
        let dark = tokens.appearance == Appearance::Dark;
        let mix = |dark_share: f32, light_share: f32| {
            let share = if dark { dark_share } else { light_share };
            color_mix_oklab(tokens.sidebar, share, tokens.foreground)
        };
        Self {
            card: if dark { mix(0.96, 1.0) } else { tokens.card },
            card_border: mix(0.87, 0.88),
            divider: mix(0.90, 0.92),
            control: tokens.shell_control,
            control_hover: mix(0.85, 0.95),
            control_border: tokens.shell_divider_header,
            highlight: tokens.shell_highlight,
            text: tokens.foreground,
            muted: tokens.muted_foreground_raised,
            primary: tokens.primary,
            primary_text: tokens.primary_foreground,
            success: tokens.success_foreground,
            warning: tokens.warning_foreground,
            error: tokens.destructive_foreground,
            switch_on: tokens.switch_on,
            switch_off: color_mix_oklab(
                tokens.input,
                if dark { 0.85 } else { 0.55 },
                tokens.foreground,
            ),
            thumb: tokens.background,
        }
    }

    pub(super) const fn tone(&self, tone: Tone) -> conn_theme::Rgba {
        match tone {
            Tone::Success => self.success,
            Tone::Warning => self.warning,
            Tone::Error => self.error,
            Tone::Muted => self.muted,
            // The accent itself is too dark for text on some themes.
            Tone::Progress => self.switch_on,
        }
    }
}

fn small(color: Hsla) -> Div {
    div()
        .text_size(px(XS_TEXT_PX))
        .line_height(px(XS_LINE_HEIGHT_PX))
        .text_color(color)
}

/// Secondary text that wraps.
pub(super) fn note(palette: &Palette, text: impl Into<SharedString>) -> Div {
    small(to_hsla(palette.muted)).child(text.into())
}

/// How a button looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Look {
    Plain,
    Primary,
    /// Inside the toolbar's group, which draws the pill.
    Grouped,
    /// Inside a row's group ([`row_group`]).
    Joined,
}

/// What a button says and to whom: its element id, the label read aloud, its glyph and its text.
pub(super) struct Label {
    pub(super) id: SharedString,
    pub(super) spoken: SharedString,
    pub(super) icon: Option<&'static str>,
    pub(super) text: &'static str,
}

/// A pill button: 28 px, and 26 inside the toolbar's 32 px group.
pub(super) fn button(
    palette: &Palette,
    look: Look,
    label: Label,
    tokens: &Tokens,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let (fill, border, text, glyph) = match look {
        Look::Plain => (
            to_hsla(palette.control),
            to_hsla(palette.control_border),
            to_hsla(palette.text),
            to_hsla(palette.muted),
        ),
        Look::Primary if disabled => {
            let (fill, text) = conn_ui::theme::disabled_primary(tokens);
            (fill, fill, text, text)
        }
        Look::Primary => {
            let (fill, text) = (to_hsla(palette.primary), to_hsla(palette.primary_text));
            (fill, fill, text, text)
        }
        Look::Grouped | Look::Joined => (
            gpui_kit::transparent_black(),
            gpui_kit::transparent_black(),
            to_hsla(palette.text),
            to_hsla(palette.muted),
        ),
    };
    let hover = match look {
        Look::Plain => to_hsla(palette.control_hover),
        Look::Primary => chrome::alpha(palette.primary, 0.90),
        Look::Grouped | Look::Joined => to_hsla(palette.highlight),
    };
    let grouped = matches!(look, Look::Grouped | Look::Joined);
    let large = look == Look::Grouped;
    let height = match look {
        Look::Plain | Look::Primary => 28.0,
        Look::Grouped => 24.0,
        Look::Joined => ROW_GROUP_BUTTON_PX,
    };
    let button = h_flex()
        .id(label.id.clone())
        .a11y_button(format!("panel.{}", label.id), label.spoken)
        .flex_shrink_0()
        .h(px(height))
        .px(px(match look {
            Look::Joined => 8.0,
            Look::Grouped => 9.0,
            Look::Plain | Look::Primary => 10.0,
        }))
        .gap(px(6.0))
        .items_center()
        .justify_center()
        .rounded(px(PILL_RADIUS_PX))
        .when(!grouped, |el| el.border_1().border_color(border))
        .bg(fill)
        .text_size(px(if large { UI_TEXT_PX } else { XS_TEXT_PX }))
        .line_height(px(if large {
            UI_LINE_HEIGHT_PX
        } else {
            XS_LINE_HEIGHT_PX
        }))
        .text_color(text)
        .children(label.icon.map(|icon| superhero_icon(icon, 14.0, glyph)))
        .child(label.text);
    let button = if disabled {
        button.when(look != Look::Primary, |el| el.opacity(0.5))
    } else {
        button
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .on_click(on_click)
    };
    button.test_support().into_any_element()
}

/// The height of a button in a [`row_group`], 2 px inside its hairline.
pub(super) const ROW_GROUP_BUTTON_PX: f32 = 22.0;

/// The 28 px pill that joins the actions of one row.
pub(super) fn row_group(palette: &Palette) -> Div {
    h_flex()
        .flex_shrink_0()
        .h(px(28.0))
        .px(px(2.0))
        .gap(px(2.0))
        .items_center()
        .rounded(px(PILL_RADIUS_PX))
        .border_1()
        .border_color(to_hsla(palette.control_border))
        .bg(to_hsla(palette.control))
}

/// The pill switch. It shows `checked` until the caller draws it again.
pub(super) fn switch(
    palette: &Palette,
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    checked: bool,
    disabled: bool,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = id.into();
    let track = if checked {
        palette.switch_on
    } else {
        palette.switch_off
    };
    let switch = h_flex()
        .id(id.clone())
        .a11y_switch(format!("panel.{id}"), label, checked)
        .flex_shrink_0()
        .w(px(30.0))
        .h(px(18.0))
        .p(px(2.0))
        .items_center()
        .when(checked, Styled::justify_end)
        .rounded(px(PILL_RADIUS_PX))
        .bg(to_hsla(track))
        .child(
            div()
                .size(px(14.0))
                .rounded(px(PILL_RADIUS_PX))
                .bg(to_hsla(palette.thumb)),
        );
    let switch = if disabled {
        switch.opacity(0.64)
    } else {
        switch.cursor_pointer().on_click(on_toggle)
    };
    switch.test_support().into_any_element()
}

/// A colored dot with its label. `dot_only` keeps the label for assistive technology.
pub(super) fn status_label(
    palette: &Palette,
    id: impl Into<SharedString>,
    status: Status,
    dot_only: bool,
) -> AnyElement {
    let id = id.into();
    let color = to_hsla(palette.tone(status.tone));
    h_flex()
        .id(id.clone())
        .a11y(Role::Status, format!("panel.{id}"), status.label)
        .flex_shrink_0()
        .items_center()
        .gap(px(6.0))
        .text_size(px(XS_TEXT_PX))
        .line_height(px(XS_LINE_HEIGHT_PX))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(
            div()
                .flex_shrink_0()
                .size(px(6.0))
                .rounded(px(PILL_RADIUS_PX))
                .bg(color),
        )
        .when(!dot_only, |el| el.child(status.label))
        .test_support()
        .into_any_element()
}

/// A 16 px glyph and a line of text, as progress and refusals show.
pub(super) fn status_line(
    palette: &Palette,
    id: impl Into<SharedString>,
    tone: Tone,
    icon: &'static str,
    text: impl Into<SharedString>,
) -> AnyElement {
    let (id, text) = (id.into(), text.into());
    let error = tone == Tone::Error;
    let role = if error { Role::Alert } else { Role::Status };
    h_flex()
        .id(id.clone())
        .a11y(role, format!("panel.{id}"), text.clone())
        .w_full()
        .items_start()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_shrink_0()
                .size(px(16.0))
                .items_center()
                .justify_center()
                .child(superhero_icon(icon, 14.0, to_hsla(palette.tone(tone)))),
        )
        .child(
            small(to_hsla(if error { palette.error } else { palette.text }))
                .flex_1()
                .min_w_0()
                .child(text),
        )
        .test_support()
        .into_any_element()
}

/// The page column: centred, 576 px at most, with the gutter around it.
fn column() -> Div {
    div().w_full().max_w(px(COLUMN_PX)).mx_auto()
}

/// The page's toolbar on the same column as its content.
pub(super) fn toolbar(palette: &Palette, content: Div) -> Div {
    div()
        .w_full()
        .flex_shrink_0()
        .px(px(GUTTER_PX))
        .py(px(8.0))
        .border_b_1()
        .border_color(to_hsla(palette.divider))
        .child(
            column().child(
                content
                    .flex()
                    .flex_row()
                    .w_full()
                    .min_h(px(32.0))
                    .items_center()
                    .gap(px(8.0)),
            ),
        )
}

/// The toolbar's title with what follows it, taking the free space.
pub(super) fn title(palette: &Palette, text: impl Into<SharedString>) -> Div {
    h_flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(14.0))
                .line_height(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(to_hsla(palette.text))
                .child(text.into()),
        )
}

/// The scrolling page under the toolbar. `centered` puts a short page in the middle.
pub(super) fn page(
    id: &'static str,
    label: impl Into<SharedString>,
    centered: bool,
    sections: Vec<AnyElement>,
) -> Stateful<Div> {
    div()
        .id(id)
        .a11y_group(format!("panel.{id}"), label)
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .px(px(GUTTER_PX))
        .pt(px(16.0))
        .pb(px(24.0))
        .child(
            column()
                .flex()
                .flex_col()
                .gap(px(24.0))
                .when(centered, |el| el.my_auto())
                .children(sections),
        )
}

/// A section: its header, 8 px, then its card.
pub(super) fn section(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    header: Div,
    body: impl IntoElement,
) -> AnyElement {
    let id = id.into();
    v_flex()
        .id(id.clone())
        .a11y_group(format!("panel.{id}"), label)
        .w_full()
        .gap(px(8.0))
        .child(header)
        .child(body)
        .test_support()
        .into_any_element()
}

pub(super) fn section_header(
    palette: &Palette,
    icon: Option<&'static str>,
    text: impl Into<SharedString>,
) -> Div {
    h_flex()
        .w_full()
        .min_h(px(24.0))
        .items_center()
        .gap(px(8.0))
        .children(icon.map(|icon| superhero_icon(icon, 16.0, to_hsla(palette.muted))))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(14.0))
                .line_height(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(to_hsla(palette.text))
                .child(text.into()),
        )
}

/// A card of rows with hairlines between them.
pub(super) struct Card {
    palette: Palette,
    element: Div,
    empty: bool,
}

impl Card {
    pub(super) fn new(palette: &Palette) -> Self {
        Self {
            palette: *palette,
            element: v_flex()
                .w_full()
                .overflow_hidden()
                .rounded(px(CARD_RADIUS_PX))
                .border_1()
                .border_color(to_hsla(palette.card_border))
                .bg(to_hsla(palette.card)),
            empty: true,
        }
    }

    /// The card of Macs that are off: dashed, without a surface.
    pub(super) fn dashed(palette: &Palette) -> Self {
        let mut card = Self::new(palette);
        card.element = card
            .element
            .border_dashed()
            .bg(gpui_kit::transparent_black());
        card
    }

    pub(super) fn row(self, row: impl IntoElement) -> Self {
        self.indented_row(0.0, row)
    }

    /// A row whose hairline starts at `from`, on the text it belongs to.
    pub(super) fn indented_row(mut self, from: f32, row: impl IntoElement) -> Self {
        let line = (!self.empty).then(|| {
            div()
                .absolute()
                .top_0()
                .left(px(from))
                .right_0()
                .h(px(1.0))
                .bg(to_hsla(self.palette.divider))
        });
        self.empty = false;
        self.element = self
            .element
            .child(div().relative().w_full().child(row).children(line));
        self
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.empty
    }
}

impl IntoElement for Card {
    type Element = Div;

    fn into_element(self) -> Div {
        self.element
    }
}

/// A row: 56 px, or 44 when it holds one line.
pub(super) fn row<I: Into<SharedString>, L: Into<SharedString>>(
    id: I,
    label: L,
    compact: bool,
) -> impl IntoElement + ParentElement + Styled + use<I, L> {
    let id = id.into();
    h_flex()
        .id(id.clone())
        .a11y_group(format!("panel.{id}"), label)
        .w_full()
        .min_h(px(if compact { 44.0 } else { 56.0 }))
        .items_center()
        .gap(px(12.0))
        .px(px(PAD_PX))
        .py(px(if compact { 12.0 } else { 10.0 }))
        .test_support()
}

pub(super) fn tile(palette: &Palette, icon: &'static str, tone: Tone) -> Div {
    div()
        .flex()
        .flex_shrink_0()
        .size(px(TILE_PX))
        .items_center()
        .justify_center()
        .rounded(px(8.0))
        .border_1()
        .border_color(to_hsla(palette.card_border))
        .child(superhero_icon(icon, 16.0, to_hsla(palette.tone(tone))))
}

/// The 48 px tile over a page that stands alone.
pub(super) fn large_tile(palette: &Palette, icon: &'static str) -> Div {
    div()
        .flex()
        .size(px(48.0))
        .items_center()
        .justify_center()
        .rounded(px(CARD_RADIUS_PX))
        .border_1()
        .border_color(to_hsla(palette.card_border))
        .bg(to_hsla(palette.card))
        .child(superhero_icon(icon, 24.0, to_hsla(palette.muted)))
}

/// A row's title.
pub(super) fn row_title(palette: &Palette, text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .font_weight(FontWeight::MEDIUM)
        .text_color(to_hsla(palette.text))
        .child(text.into())
}

/// A row's text: the title over what follows.
pub(super) fn copy(palette: &Palette, text: impl Into<SharedString>) -> Div {
    v_flex()
        .flex_1()
        .min_w_0()
        .child(row_title(palette, text).truncate())
}

/// The two-part bar under progress.
pub(super) fn progress_bar(palette: &Palette, second: bool) -> Div {
    let on = chrome::alpha(palette.text, 0.60);
    let part = |lit: bool| {
        div()
            .flex_1()
            .h(px(4.0))
            .rounded(px(PILL_RADIUS_PX))
            .bg(if lit {
                on
            } else {
                to_hsla(palette.control_border)
            })
    };
    h_flex()
        .w(px(96.0))
        .gap(px(4.0))
        .child(part(true))
        .child(part(second))
}

#[cfg(test)]
mod tests {
    use conn_theme::Rgba;

    use super::*;

    fn luminance(color: Rgba) -> f32 {
        let linear = |c: f32| {
            if c <= 0.040_45 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
    }

    fn contrast(a: Rgba, b: Rgba) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn devices_every_named_icon_is_in_the_app() {
        use gpui_kit::AssetSource as _;
        let sources = [
            include_str!("layout.rs"),
            include_str!("lib.rs"),
            include_str!("pages.rs"),
            include_str!("ui.rs"),
            include_str!("vm_screen.rs"),
            include_str!("workspace.rs"),
        ];
        let mut seen = 0;
        for path in sources.iter().flat_map(|source| source.split('"')) {
            let icon = path.starts_with("superhero/") || path.starts_with("brand/");
            if icon && path.ends_with(".svg") {
                let asset = conn_assets::superhero::AppAssets.load(path).expect(path);
                assert!(asset.is_some(), "{path}");
                seen += 1;
            }
        }
        assert!(seen > 20, "{seen}");
    }

    /// WCAG AA: 4.5 for text, 3 for the switch track that tells on from off.
    #[test]
    fn devices_text_and_switches_meet_aa_on_their_surfaces() {
        for id in ["dark-ocean", "conn-dark", "conn-light"] {
            let tokens = Tokens::derive(&conn_theme::theme_by_id(id).expect("theme"));
            let palette = Palette::of(&tokens);
            for surface in [palette.card, tokens.shell_panel] {
                for (name, color) in [
                    ("text", palette.text),
                    ("muted", palette.muted),
                    ("success", palette.tone(Tone::Success)),
                    ("warning", palette.tone(Tone::Warning)),
                    ("error", palette.tone(Tone::Error)),
                    ("progress", palette.tone(Tone::Progress)),
                ] {
                    let ratio = contrast(color, surface);
                    assert!(ratio >= 4.5, "{id} {name}: {ratio}");
                }
                let ratio = contrast(palette.switch_on, surface);
                assert!(ratio >= 3.0, "{id} switch: {ratio}");
            }
            let ratio = contrast(palette.primary_text, palette.primary);
            assert!(ratio >= 4.5, "{id} primary: {ratio}");
            let ratio = contrast(palette.text, palette.control);
            assert!(ratio >= 4.5, "{id} control: {ratio}");
        }
    }
}
