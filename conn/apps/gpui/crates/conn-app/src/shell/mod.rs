//! Conn window shell primitives: separate rounded cards on the outer shell.
//!
//! Follows `docs/design-spec.md` §1 and the desktop design lab (`tools/design-labs/lab-gpui`):
//! - Each visible card (thread list, thread, right panel) stands on its own, `4px` from the window
//!   edge (`ShellGeometry::shell_inset_px`) and `4px` ([`PANEL_GAP_PX`]) from the next card.
//! - Every card has four `14px` corners (`ShellGeometry::shell_corner_px`, concentric with the
//!   native macOS outer `NSWindow` corner across the `4px` inset), the same fill
//!   ([`card_fill`]) and no line around it.
//! - A gap is bare outer shell over the window's full height. Between two headers a short divider
//!   stands in the middle of it.
//! - Below [`NARROW_WINDOW_PX`] the thread list and the right panel lie over the thread
//!   ([`narrow_overlay`]).

use conn_theme::{Appearance, Rgba, ShellGeometry, Tokens, color_mix_oklab};
pub(crate) use conn_ui::chrome::{CardClip, card_corners, card_fill};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Bounds, Corners, Div, InteractiveElement as _, MouseButton, ParentElement as _, Pixels, Size,
    Styled as _, WindowControlArea, div, point, px, size,
};

use crate::theme::hsla;

/// Left inset reserving space for macOS traffic lights (`x = 90px`).
pub(crate) const MACOS_TRAFFIC_LIGHTS_INSET_PX: f32 = 90.0;
/// The space of a card's fill around its content, on every side.
pub(crate) const CARD_EDGE_PX: f32 = 0.5;
/// The outer shell shown between two cards. A layout counts it once, as a column of its own.
pub(crate) const PANEL_GAP_PX: f32 = 4.0;
/// The divider in the header's part of a gap.
pub(crate) const HEADER_DIVIDER_WIDTH_PX: f32 = 1.0;
pub(crate) const HEADER_DIVIDER_HEIGHT_PX: f32 = 16.0;
/// How far a gap's resize handle reaches into the card on either side.
pub(crate) const GAP_GRAB_PX: f32 = 4.0;

/// Windows narrower than this lay the thread list and the right panel over the thread. The app's
/// own minimum width is not below it; `CONN_GPUI_WINDOW` can open a narrower window.
const NARROW_WINDOW_PX: f32 = 760.0;
const NARROW_SIDEBAR_WIDTH_PX: f32 = 233.0;
const NARROW_PANEL_MAX_WIDTH_PX: f32 = 310.0;
const NARROW_PANEL_WINDOW_FRACTION: f32 = 0.82;

/// Whether a window `viewport_w` wide lays its side cards over the thread.
#[must_use]
pub(crate) fn is_narrow(viewport_w: f32) -> bool {
    viewport_w < NARROW_WINDOW_PX
}

/// Where the thread list lies in a narrow window: the full height at the leading edge.
#[must_use]
pub(crate) fn narrow_sidebar_bounds(viewport: Size<Pixels>) -> Bounds<Pixels> {
    Bounds::new(
        point(px(0.0), px(0.0)),
        size(px(NARROW_SIDEBAR_WIDTH_PX), viewport.height),
    )
}

/// Where the right panel lies in a narrow window: under the thread's header, at the trailing edge.
#[must_use]
pub(crate) fn narrow_panel_bounds(
    viewport: Size<Pixels>,
    geometry: &ShellGeometry,
) -> Bounds<Pixels> {
    let width = narrow_panel_width(f32::from(viewport.width));
    Bounds::from_corners(
        point(viewport.width - px(width), px(geometry.header_height_px)),
        point(viewport.width, viewport.height),
    )
}

/// The right panel's fixed width in a narrow window.
#[must_use]
pub(crate) fn narrow_panel_width(viewport_w: f32) -> f32 {
    NARROW_PANEL_MAX_WIDTH_PX.min(viewport_w * NARROW_PANEL_WINDOW_FRACTION)
}

/// The outer shell's fill. The shared `shell_fill` also reaches Conn for iPhone, so the Mac's
/// darker light shell is mixed here: opaque, as a tint over the window's material would take its
/// colour from the wallpaper and lose the gaps between the light cards.
#[must_use]
pub(crate) fn outer_shell_fill(tokens: &Tokens) -> Rgba {
    match tokens.appearance {
        Appearance::Light => color_mix_oklab(tokens.sidebar, 0.95, tokens.foreground),
        Appearance::Dark => tokens.shell_fill,
    }
}

/// `muted` text or an icon as it stands on the outer shell (the headers): darker in light, to
/// keep a contrast of 4.5:1.
#[must_use]
pub(crate) fn muted_on_outer_shell(tokens: &Tokens, muted: Rgba) -> Rgba {
    match tokens.appearance {
        Appearance::Light => color_mix_oklab(muted, 0.92, Rgba::new(0.0, 0.0, 0.0, 1.0)),
        Appearance::Dark => muted,
    }
}

/// Which sides of a card have a gap and another card. The gap is a column of its own, so only the
/// other sides keep the inset to the window's edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Beside {
    pub(crate) left: bool,
    pub(crate) right: bool,
}

/// The corners of a card's content, inside its [`CARD_EDGE_PX`].
#[must_use]
pub(crate) fn card_content_corners(geometry: &ShellGeometry) -> Corners<Pixels> {
    card_corners(geometry).map(|radius| *radius - px(CARD_EDGE_PX))
}

/// Builds a shell card around `content`.
#[must_use]
pub(crate) fn inset_card(
    tokens: &Tokens,
    geometry: &ShellGeometry,
    beside: Beside,
    content: Div,
) -> Div {
    let inset = px(geometry.shell_inset_px);
    let margin = |beside: bool| if beside { px(0.0) } else { inset };
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .ml(margin(beside.left))
        .mr(margin(beside.right))
        .mb(inset)
        .p(px(CARD_EDGE_PX))
        .rounded(px(geometry.shell_corner_px))
        .bg(hsla(card_fill(tokens)))
        .child(
            content
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_hidden(),
        )
}

/// The outer shell between two cards. Its header part moves the window, as the headers beside it,
/// and shows the `divider` between them: decoration, so the pointer goes through it.
#[must_use]
pub(crate) fn panel_gap(tokens: &Tokens, geometry: &ShellGeometry, divider: bool) -> Div {
    let header = div()
        .w_full()
        .h(px(geometry.header_height_px))
        .flex()
        .items_center()
        .justify_center()
        .when(divider, |header| {
            header.child(
                div()
                    .flex_none()
                    .w(px(HEADER_DIVIDER_WIDTH_PX))
                    .h(px(HEADER_DIVIDER_HEIGHT_PX))
                    .bg(hsla(tokens.shell_divider_header)),
            )
        });
    div()
        .w(px(PANEL_GAP_PX))
        .h_full()
        .flex_shrink_0()
        .child(window_drag_area(header))
}

/// Makes `area` of a header move the window, and zoom it on a double click.
#[must_use]
pub(crate) fn window_drag_area<E: gpui_kit::InteractiveElement>(area: E) -> E {
    area.window_control_area(WindowControlArea::Drag)
        .on_mouse_down(MouseButton::Left, |event, window, _| {
            move_or_zoom(event.click_count == 2, window);
        })
}

#[cfg(not(test))]
fn move_or_zoom(zoom: bool, window: &gpui_kit::Window) {
    if zoom {
        window.zoom_window();
    } else {
        window.start_window_move();
    }
}

/// The test platform can do neither: it panics. A test reads [`header_presses`] instead.
#[cfg(test)]
fn move_or_zoom(zoom: bool, _: &gpui_kit::Window) {
    HEADER_PRESSES.with_borrow_mut(|presses| presses.push(zoom));
}

#[cfg(test)]
thread_local! {
    static HEADER_PRESSES: std::cell::RefCell<Vec<bool>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The presses that reached a [`window_drag_area`] since the last call, and whether each zooms.
#[cfg(test)]
pub(crate) fn header_presses() -> Vec<bool> {
    HEADER_PRESSES.take()
}

/// The edge of the window a [`narrow_overlay`] lies at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverlayEdge {
    Leading,
    Trailing,
}

/// A side card over the thread in a narrow window: its own opaque piece of the outer shell at
/// `bounds`, with corners on its open side that are concentric with the card's.
#[must_use]
pub(crate) fn narrow_overlay(
    tokens: &Tokens,
    geometry: &ShellGeometry,
    edge: OverlayEdge,
    bounds: Bounds<Pixels>,
) -> Div {
    let radius = px(geometry.shell_corner_px + geometry.shell_inset_px);
    let overlay = div()
        .absolute()
        .left(bounds.left())
        .top(bounds.top())
        .w(bounds.size.width)
        .h(bounds.size.height)
        .occlude()
        .bg(hsla(outer_shell_fill(tokens).with_alpha(1.0)));
    let (overlay, shadow_x) = match edge {
        OverlayEdge::Leading => (overlay.rounded_tr(radius).rounded_br(radius), 6.0),
        OverlayEdge::Trailing => (overlay.rounded_tl(radius).rounded_bl(radius), -6.0),
    };
    overlay.shadow(vec![gpui_kit::BoxShadow {
        color: gpui_kit::hsla(0.0, 0.0, 0.0, 0.20),
        offset: point(px(shadow_x), px(0.0)),
        blur_radius: px(16.0),
        spread_radius: px(0.0),
        inset: false,
    }])
}

#[cfg(test)]
mod tests;
