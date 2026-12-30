//! The layout primitives of the Devices pages, from the approved design (`tools/design-labs/lab-gpui`).
//!
//! The list, Manage and what a platform needs share one grid: a docked bar and, 4 px from the panel's edges as its
//! containers are, cards with 16 px corners and rows of a 32 px tile and two lines of text. Only "Turn on a Mac" stands
//! in a column in the middle. A state is grey text, a problem a colored dot with its text, never a fill.

use conn_theme::{Appearance, Rgba, Tokens, color_mix_oklab};
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{
    self, BAR_CONTROL_PX, BAR_CONTROL_RADIUS_PX, BAR_FIELD_GAP_PX, BAR_FIELD_ICON_PX,
    BAR_FIELD_PAD_PX, BAR_INSET_PX, BarEdge, CARD_LIST_CLEAR_PX, PILL_RADIUS_PX, UI_TEXT_PX,
    XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, FontWeight, Hsla, Role, SharedString, Stateful,
    StatefulInteractiveElement, Window, div, px,
};

use conn_client::device_hub::DevicePlatform;

use super::macs::Tone;

pub(super) const APPLE: &str = "brand/apple.svg";
const ANDROID: &str = "brand/android.svg";

pub(super) const fn platform_icon(platform: DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => APPLE,
        DevicePlatform::Android => ANDROID,
    }
}

/// The column of "Turn on a Mac" and the space around it.
const GUTTER_PX: f32 = 16.0;
const COLUMN_PX: f32 = 576.0;
/// Between a bar's containers and the first card, from one card to the next, and from the panel's edge to plain words.
const CARD_GAP_PX: f32 = 12.0;
const PAD_PX: f32 = 6.0;
const TILE_PX: f32 = 32.0;
/// A tile's corners run parallel to its card's, [`PAD_PX`] further out.
const TILE_RADIUS_PX: f32 = 10.0;
const CARD_RADIUS_PX: f32 = TILE_RADIUS_PX + PAD_PX;
const ROW_PX: f32 = TILE_PX + 2.0 * PAD_PX;
const LINE_PX: f32 = 16.0;
/// Where a row's text starts: past the padding, the tile and its gap.
pub(super) const TEXT_X_PX: f32 = PAD_PX + TILE_PX + PAD_PX;
/// Over a row's first line when the row grows with what is under it: that line stays where a row of one has it.
pub(super) const TOP_LINE_PAD_PX: f32 = (ROW_PX - LINE_PX) / 2.0;

/// The theme's colors for these pages.
#[derive(Clone, Copy, Debug)]
pub(super) struct Palette {
    pub(super) card: Rgba,
    card_border: Rgba,
    divider: Rgba,
    control: Rgba,
    control_hover: Rgba,
    control_border: Rgba,
    pub(super) text: Rgba,
    pub(super) muted: Rgba,
    pub(super) primary: Rgba,
    pub(super) primary_text: Rgba,
    warning: Rgba,
    error: Rgba,
    switch_on: Rgba,
    switch_off: Rgba,
    thumb: Rgba,
    /// The tile of a Mac or a screen, and the mark on it.
    mac: (Rgba, Rgba),
    apple_device: Rgba,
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
            text: tokens.foreground,
            muted: tokens.muted_foreground_raised,
            primary: tokens.primary,
            primary_text: tokens.primary_foreground,
            warning: tokens.warning_foreground,
            error: tokens.destructive_foreground,
            switch_on: tokens.switch_on,
            switch_off: color_mix_oklab(
                tokens.input,
                if dark { 0.85 } else { 0.55 },
                tokens.foreground,
            ),
            thumb: tokens.background,
            mac: if dark {
                (Rgba::WHITE, tokens.sidebar)
            } else {
                (tokens.foreground, Rgba::WHITE)
            },
            apple_device: if dark {
                conn_theme::CONN_BLUE_DARK
            } else {
                conn_theme::CONN_BLUE_LIGHT
            },
        }
    }

    pub(super) const fn tone(&self, tone: Tone) -> Rgba {
        match tone {
            Tone::Warning => self.warning,
            Tone::Error => self.error,
            Tone::Success | Tone::Muted | Tone::Progress => self.muted,
        }
    }

    /// The fill of a tile and the mark on it.
    const fn tile(&self, kind: Kind) -> (Rgba, Rgba) {
        match kind {
            Kind::Mac => self.mac,
            Kind::Device(DevicePlatform::Ios) => (self.apple_device, Rgba::WHITE),
            Kind::Device(DevicePlatform::Android) => (conn_theme::ANDROID_GREEN, Rgba::WHITE),
            Kind::Problem => (self.warning, self.card),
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
}

/// What a button says and to whom: its element id, the label read aloud, its glyph and its text.
pub(super) struct Label {
    pub(super) id: SharedString,
    pub(super) spoken: SharedString,
    pub(super) icon: Option<&'static str>,
    pub(super) text: &'static str,
}

/// A 28 px button with words, outside a bar.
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
    };
    let hover = match look {
        Look::Plain => to_hsla(palette.control_hover),
        Look::Primary => chrome::alpha(palette.primary, 0.90),
    };
    let button = h_flex()
        .id(label.id.clone())
        .a11y_button(format!("panel.{}", label.id), label.spoken)
        .flex_shrink_0()
        .h(px(BAR_CONTROL_PX))
        .px(px(10.0))
        .gap(px(6.0))
        .items_center()
        .justify_center()
        .rounded(px(BAR_CONTROL_RADIUS_PX))
        .border_1()
        .border_color(border)
        .bg(fill)
        .text_size(px(XS_TEXT_PX))
        .line_height(px(XS_LINE_HEIGHT_PX))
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

/// A state: grey words, or a colored dot and words for a problem.
pub(super) fn status_label(
    palette: &Palette,
    id: impl Into<SharedString>,
    tone: Tone,
    label: impl Into<SharedString>,
) -> AnyElement {
    let (id, label) = (id.into(), label.into());
    let color = to_hsla(palette.tone(tone));
    let problem = tone.is_problem();
    h_flex()
        .id(id.clone())
        .a11y(Role::Status, format!("panel.{id}"), label.clone())
        .min_w_0()
        .items_center()
        .gap(px(6.0))
        .text_size(px(XS_TEXT_PX))
        .line_height(px(XS_LINE_HEIGHT_PX))
        .when(problem, |el| el.font_weight(FontWeight::MEDIUM))
        .text_color(color)
        .when(problem, |el| {
            el.child(
                div()
                    .flex_shrink_0()
                    .size(px(6.0))
                    .rounded(px(PILL_RADIUS_PX))
                    .bg(color),
            )
        })
        .child(div().min_w_0().truncate().child(label))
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

/// A page's docked bar. `line` draws the line under it: the list has none, its bar is a search over it.
pub(super) fn toolbar(
    tokens: &Tokens,
    label: &'static str,
    line: bool,
) -> impl IntoElement + ParentElement + use<> {
    let bar = if line {
        chrome::bar(tokens, BarEdge::Top)
    } else {
        chrome::bar_row(tokens)
    };
    bar.id("device-toolbar")
        .a11y(Role::Toolbar, "panel.device-toolbar", label)
        .test_support()
}

/// A page's name in its bar, taking the free space with what follows it.
pub(super) fn title(palette: &Palette, text: impl Into<SharedString>) -> Div {
    h_flex()
        .flex_1()
        .min_w_0()
        .items_center()
        .gap(px(8.0))
        .child(heading(palette, text))
}

fn heading(palette: &Palette, text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(px(14.0))
        .line_height(px(20.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(to_hsla(palette.text))
        .child(text.into())
}

fn scroller(id: &'static str, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .a11y_group(format!("panel.{id}"), label)
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
}

/// The scrolling page under a bar: cards from the bar's first container to its last one, at any width.
pub(super) fn page(
    id: &'static str,
    label: impl Into<SharedString>,
    sections: Vec<AnyElement>,
) -> Stateful<Div> {
    scroller(id, label)
        .pt(px(CARD_GAP_PX - BAR_INSET_PX))
        .px(px(BAR_INSET_PX))
        .mb(px(CARD_LIST_CLEAR_PX))
        .child(v_flex().w_full().gap(px(CARD_GAP_PX)).children(sections))
}

/// A short page in the middle, in a column of 576 px at most.
pub(super) fn centered_page(
    id: &'static str,
    label: impl Into<SharedString>,
    sections: Vec<AnyElement>,
) -> Stateful<Div> {
    scroller(id, label)
        .px(px(GUTTER_PX))
        .pt(px(16.0))
        .pb(px(24.0))
        .child(
            v_flex()
                .w_full()
                .max_w(px(COLUMN_PX))
                .m_auto()
                .gap(px(24.0))
                .children(sections),
        )
}

/// A section: its header, 4 px, then its cards.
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
        .gap(px(4.0))
        .child(header)
        .child(body)
        .test_support()
        .into_any_element()
}

/// Cards under each other in one section.
pub(super) fn card_stack() -> Div {
    v_flex().w_full().gap(px(CARD_GAP_PX))
}

/// A heading, laid out as the search over it: its icon under the search's, its words under the search's text. What
/// stands at its end has its middle over that of the last action in the rows.
pub(super) fn section_header(
    palette: &Palette,
    icon: Option<&'static str>,
    text: impl Into<SharedString>,
) -> Div {
    let words_x = CARD_GAP_PX - BAR_INSET_PX;
    h_flex()
        .w_full()
        .min_h(px(BAR_CONTROL_PX))
        .items_center()
        .gap(px(BAR_FIELD_GAP_PX))
        .pl(px(if icon.is_some() {
            BAR_FIELD_PAD_PX
        } else {
            words_x
        }))
        // The card's line and padding, and half of what a container is wider than the bare icon.
        .pr(px(1.0 + PAD_PX + 2.0))
        .children(icon.map(|icon| {
            div()
                .id("device-section-icon")
                .flex_shrink_0()
                .child(superhero_icon(
                    icon,
                    BAR_FIELD_ICON_PX,
                    to_hsla(palette.muted),
                ))
                .test_support()
        }))
        .child(heading(palette, text))
}

/// A note that stands on the page itself, its words 12 px from the panel's edge.
pub(super) fn page_note(palette: &Palette, text: impl Into<SharedString>) -> Div {
    note(palette, text).px(px(CARD_GAP_PX - BAR_INSET_PX))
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

/// A row: 44 px, more where its text wraps.
pub(super) fn row<I: Into<SharedString>, L: Into<SharedString>>(
    id: I,
    label: L,
) -> impl IntoElement + ParentElement + Styled + StatefulInteractiveElement + use<I, L> {
    let id = id.into();
    h_flex()
        .id(id.clone())
        .a11y_group(format!("panel.{id}"), label)
        .w_full()
        .min_h(px(ROW_PX))
        .items_center()
        .gap(px(PAD_PX))
        .p(px(PAD_PX))
        .test_support()
}

/// A row without a tile, for a [`status_line`]: its glyph stands in the middle of the tiles' column.
pub(super) fn status_row<I: Into<SharedString>, L: Into<SharedString>>(
    id: I,
    label: L,
) -> impl IntoElement + ParentElement + Styled + use<I, L> {
    row(id, label)
        .px(px(PAD_PX + (TILE_PX - LINE_PX) / 2.0))
        .py(px(TOP_LINE_PAD_PX))
}

/// What a tile stands for, which its color says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A Mac or a screen, virtual ones too.
    Mac,
    Device(DevicePlatform),
    Problem,
}

fn solid_tile(palette: &Palette, icon: &'static str, kind: Kind, size: f32) -> Div {
    let (fill, mark) = palette.tile(kind);
    // Apple's and Android's marks carry their weight low: half a pixel up, they look centered.
    let lift = if icon.starts_with("brand/") { 0.5 } else { 0.0 };
    div()
        .flex()
        .flex_shrink_0()
        .size(px(size))
        .items_center()
        .justify_center()
        .bg(to_hsla(fill))
        .child(div().relative().bottom(px(lift)).child(superhero_icon(
            icon,
            size / 2.0,
            to_hsla(mark),
        )))
}

pub(super) fn tile(palette: &Palette, icon: &'static str, kind: Kind) -> Div {
    solid_tile(palette, icon, kind, TILE_PX).rounded(px(TILE_RADIUS_PX))
}

/// The 48 px tile over a page that stands alone.
pub(super) fn large_tile(palette: &Palette, icon: &'static str, kind: Kind) -> Div {
    solid_tile(palette, icon, kind, 48.0).rounded(px(12.0))
}

/// A row's title.
pub(super) fn row_title(palette: &Palette, text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .text_size(px(UI_TEXT_PX))
        .line_height(px(LINE_PX))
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

    /// WCAG AA: 4.5 for text, 3 for a tile's mark and for the switch track that tells on from off.
    #[test]
    fn devices_text_and_switches_meet_aa_on_their_surfaces() {
        for id in ["dark-ocean", "conn-dark", "conn-light"] {
            let tokens = Tokens::derive(&conn_theme::theme_by_id(id).expect("theme"));
            let palette = Palette::of(&tokens);
            for surface in [palette.card, tokens.shell_panel] {
                for (name, color) in [
                    ("text", palette.text),
                    ("muted", palette.muted),
                    ("warning", palette.tone(Tone::Warning)),
                    ("error", palette.tone(Tone::Error)),
                ] {
                    let ratio = contrast(color, surface);
                    assert!(ratio >= 4.5, "{id} {name}: {ratio}");
                }
                let ratio = contrast(palette.switch_on, surface);
                assert!(ratio >= 3.0, "{id} switch: {ratio}");
            }
            for kind in [
                Kind::Mac,
                Kind::Device(DevicePlatform::Ios),
                Kind::Device(DevicePlatform::Android),
                Kind::Problem,
            ] {
                let (fill, mark) = palette.tile(kind);
                let ratio = contrast(mark, fill);
                assert!(ratio >= 3.0, "{id} {kind:?}: {ratio}");
            }
            let ratio = contrast(palette.primary_text, palette.primary);
            assert!(ratio >= 4.5, "{id} primary: {ratio}");
            let ratio = contrast(palette.text, palette.control);
            assert!(ratio >= 4.5, "{id} control: {ratio}");
        }
    }
}
