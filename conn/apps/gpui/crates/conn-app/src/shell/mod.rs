//! Conn window shell primitives: inset cards and full-height two-tone dividers.
//!
//! Follows `docs/design-spec.md` §1 and `apps/web/src/index.css`:
//! - Outer shell inset: `4px` (`ShellGeometry::shell_inset_px`).
//! - Inset cards have `24px` exposed top corners (concentric with the `32px` pill toolbars and
//!   their `8px` inset) and `14px` exposed bottom corners (`ShellGeometry::shell_corner_px`,
//!   matching the native macOS outer `NSWindow` corner across the `4px` inset), while joined
//!   interior seams stay square (`0px`).
//! - Exposed card edges carry a `0.5px` `shell_inner_border`; joined panel
//!   edges drop their border so the single `1px` two-tone divider owns the seam.
//! - Full-height `1px` dividers paint `shell_divider_header` through the top
//!   `44px` header band and `shell_divider` below.

use conn_theme::{ShellGeometry, Tokens};
pub(crate) use conn_ui::chrome::{CardClip, CardJoin};
use gpui_kit::{Div, ParentElement as _, Styled as _, div, px};

use crate::theme::hsla;

/// Left inset reserving space for macOS traffic lights (`x = 90px`).
pub(crate) const MACOS_TRAFFIC_LIGHTS_INSET_PX: f32 = 90.0;
/// Half-pixel inner panel border width (`0.5px` on exposed edges).
pub(crate) const INNER_BORDER_PX: f32 = 0.5;
/// Full-height seam divider width (`1px`).
pub(crate) const DIVIDER_WIDTH_PX: f32 = 1.0;

/// Builds a `shell-inner-panel` card: painted with `tokens.shell_inner_fill`,
/// inset `4px` from exposed window edges, `24px` top / `14px` bottom outer
/// corner radii on unjoined sides (`0px` on joined seams), and a `0.5px`
/// `tokens.shell_inner_border` on exposed edges only.
#[must_use]
pub(crate) fn inset_card(tokens: &Tokens, geometry: &ShellGeometry, join: CardJoin) -> Div {
    let inset = px(geometry.shell_inset_px);
    let corners = join.corners(geometry);
    let border = px(INNER_BORDER_PX);

    let mut card = div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_hidden()
        .bg(hsla(tokens.shell_inner_fill))
        .mb(inset)
        .border_color(hsla(tokens.shell_inner_border))
        .border_t(border)
        .border_b(border)
        .rounded_tl(corners.top_left)
        .rounded_tr(corners.top_right)
        .rounded_bl(corners.bottom_left)
        .rounded_br(corners.bottom_right);

    if join.left {
        card = card.border_l(px(0.0));
    } else {
        card = card.ml(inset).border_l(border);
    }

    if join.right {
        card = card.border_r(px(0.0));
    } else {
        card = card.mr(inset).border_r(border);
    }

    card
}

/// Builds a full-height `1px` two-tone vertical seam divider between adjacent
/// shell columns: `shell_divider_header` for the top `44px`, `shell_divider`
/// below.
#[must_use]
pub(crate) fn two_tone_divider(tokens: &Tokens, geometry: &ShellGeometry) -> Div {
    div()
        .flex()
        .flex_col()
        .w(px(DIVIDER_WIDTH_PX))
        .h_full()
        .flex_shrink_0()
        .child(
            div()
                .w_full()
                .h(px(geometry.header_height_px))
                .flex_shrink_0()
                .bg(hsla(tokens.shell_divider_header)),
        )
        .child(div().w_full().flex_1().bg(hsla(tokens.shell_divider)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Bounds, Corners, point};

    #[test]
    fn a_browser_toolbar_or_footer_keeps_its_join_with_the_frame_square() {
        let card = Bounds::from_corners(point(px(4.0), px(44.0)), point(px(804.0), px(644.0)));
        let corners = CardJoin::default().corners(&ShellGeometry::default());
        let clip = CardClip::default();
        clip.set(card, corners);

        let below_toolbar =
            Bounds::from_corners(card.origin + point(px(0.0), px(44.0)), card.bottom_right());
        assert_eq!(
            clip.frame_corners(below_toolbar),
            Corners {
                bottom_left: corners.bottom_left,
                bottom_right: corners.bottom_right,
                ..Default::default()
            }
        );
        let above_footer =
            Bounds::from_corners(card.origin, card.bottom_right() - point(px(0.0), px(32.0)));
        assert_eq!(
            clip.frame_corners(above_footer),
            Corners {
                top_left: corners.top_left,
                top_right: corners.top_right,
                ..Default::default()
            }
        );
    }

    #[test]
    fn inner_shell_exposed_corners_match_top_24px_and_bottom_14px_across_all_five_layouts() {
        let geometry = ShellGeometry::default();
        let top = px(conn_ui::chrome::SHELL_TOP_CORNER_PX);
        let bottom = px(geometry.shell_corner_px);
        let zero = gpui_kit::Pixels::ZERO;
        let all_exposed = Corners {
            top_left: top,
            top_right: top,
            bottom_left: bottom,
            bottom_right: bottom,
        };
        let left_exposed = Corners {
            top_left: top,
            bottom_left: bottom,
            top_right: zero,
            bottom_right: zero,
        };
        let right_exposed = Corners {
            top_left: zero,
            bottom_left: zero,
            top_right: top,
            bottom_right: bottom,
        };
        let joined_both = Corners {
            top_left: zero,
            bottom_left: zero,
            top_right: zero,
            bottom_right: zero,
        };

        // 1. Default (sidebar open, right panel closed): sidebar TL 24 / BL 14, chat TR 24 / BR 14.
        assert_eq!(
            CardJoin {
                left: false,
                right: true
            }
            .corners(&geometry),
            left_exposed
        );
        assert_eq!(
            CardJoin {
                left: true,
                right: false
            }
            .corners(&geometry),
            right_exposed
        );
        // 2. Right panel open (sidebar + chat + panel): chat 0 all around, panel TR 24 / BR 14.
        assert_eq!(
            CardJoin {
                left: true,
                right: true
            }
            .corners(&geometry),
            joined_both
        );
        assert_eq!(
            CardJoin {
                left: true,
                right: false
            }
            .corners(&geometry),
            right_exposed
        );
        // 3. Collapsed sidebar (chat alone): chat TL/TR 24, BL/BR 14.
        assert_eq!(
            CardJoin {
                left: false,
                right: false
            }
            .corners(&geometry),
            all_exposed
        );
        // 4. Collapsed sidebar + right panel open: chat TL 24 / BL 14, panel TR 24 / BR 14.
        assert_eq!(
            CardJoin {
                left: false,
                right: true
            }
            .corners(&geometry),
            left_exposed
        );
        assert_eq!(
            CardJoin {
                left: true,
                right: false
            }
            .corners(&geometry),
            right_exposed
        );
        // 5. Maximized right panel (owns window leading edge when sidebar collapsed): TL/TR 24, BL/BR 14.
        assert_eq!(
            CardJoin {
                left: false,
                right: false
            }
            .corners(&geometry),
            all_exposed
        );
        assert_eq!(geometry.shell_corner_px, 14.0);
    }
}
