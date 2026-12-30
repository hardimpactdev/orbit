//! Left-edge message minimap / TOC scrubber (`TimelineMinimap.tsx` parity) and
//! "Jump to latest" pill for long chat threads.
//!
//! Matches Conn (`apps/web/src/components/chat/TimelineMinimap.tsx`):
//! - Anchored on the **left** edge of the chat card (`left: 12px`, vertically centered).
//! - Subtle `1px` vertical spine (`border/15`) behind left-aligned `2px` horizontal ticks.
//! - **Fisheye magnification wave** around the hovered (or active) tick:
//!   `distance 0 -> 24px`, `distance 1 -> 16px`, `distance 2 -> 10px`, `distance >= 3 -> 8px`.
//! - Hovering a tick reveals a single rounded `dropdown-glass` preview card directly beside
//!   that tick showing the prompt line (and optional assistant snippet), clicking teleports
//!   straight to that turn.
//! - Quiet `↑` / `↓` buttons above and below the rail step between adjacent user turns.

use conn_theme::Tokens;
use gpui_kit::TestSupportExt as _;
use gpui_kit::{
    AnimationExt as _, AnyElement, Context, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, SharedString, SpringAnimation, SpringConfig,
    StatefulInteractiveElement, Styled, div, px,
};

use super::cache::TocEntry;
use super::color::{hsla, hsla_alpha};
use super::{BODY_FONT_PX, ChatView, icons};
use crate::a11y::ConnA11yExt as _;

/// Maximum ticks drawn on the rail so 200+ turn threads stay compact and legible.
const MAX_VISIBLE_TICKS: usize = 36;
/// Vertical spacing per tick row (px) so preview tooltip aligns vertically with the hovered tick.
const TICK_ROW_HEIGHT_PX: f32 = 10.0;

/// Tick length spring: critically damped (`damping = 2 * sqrt(stiffness * mass)`), natural
/// frequency 54 rad/s, so a length change settles in about 75 ms. That is twice as fast as web's
/// `duration-150` (Nick, #304).
const TICK_SPRING: SpringConfig = SpringConfig::new(2916.0, 108.0, 1.0);

/// Prev/next chevron buttons are 20px boxes. Their glyph is centred on the idle tick, which
/// starts at the rail's left edge and is 8px wide, so the box starts `4 - 10` px left of it.
const NAV_BUTTON_PX: f32 = 20.0;
const IDLE_TICK_WIDTH_PX: f32 = 8.0;
const NAV_BUTTON_LEFT_PX: f32 = IDLE_TICK_WIDTH_PX / 2.0 - NAV_BUTTON_PX / 2.0;

/// Fisheye width curve matching `TimelineMinimap.tsx` (`w-6` = 24px scaled by `1.0 / 0.667 / 0.417 / 0.333`).
#[must_use]
pub(super) fn tick_width_for_distance(distance: Option<usize>) -> f32 {
    match distance {
        Some(0) => 24.0,
        Some(1) => 16.0,
        Some(2) => 10.0,
        _ => 8.0,
    }
}

/// Computes which TOC indices appear as visual tick marks on the rail.
/// Always preserves the first turn, the last turn, and the currently active turn.
pub(super) fn sample_tick_indices(total: usize, active: Option<usize>) -> Vec<usize> {
    if total <= MAX_VISIBLE_TICKS {
        return (0..total).collect();
    }
    let mut indices = Vec::with_capacity(MAX_VISIBLE_TICKS + 1);
    let last = total - 1;
    let denom = MAX_VISIBLE_TICKS - 1;
    for slot in 0..MAX_VISIBLE_TICKS {
        let idx = (slot * last) / denom;
        if indices.last().copied() != Some(idx) {
            indices.push(idx);
        }
    }
    if let Some(active_idx) = active
        && active_idx < total
        && !indices.contains(&active_idx)
        && let Some((slot, _)) = indices
            .iter()
            .enumerate()
            .skip(1)
            .take(indices.len().saturating_sub(2))
            .min_by_key(|(_, idx)| idx.abs_diff(active_idx))
    {
        indices[slot] = active_idx;
    }
    indices.sort_unstable();
    indices.dedup();
    indices
}

/// Where the minimap starts from the thread's left edge: in the 48px beside a wide thread's
/// composer, or 6px in the space beside the messages' text. That space holds its idle 8px ticks
/// and the chevrons above and below them, all clear of the 4px where the gap beside the thread is
/// dragged (`shell::GAP_GRAB_PX`).
const RAIL_LEFT_PX: f32 = 12.0;
const COMPACT_RAIL_LEFT_PX: f32 = 6.0;
/// Where a compact minimap ends, short of the messages' text.
const COMPACT_RAIL_END_PX: f32 = 16.0;
/// The width a tick row takes pointer presses over.
const RAIL_HIT_PX: f32 = 30.0;
/// A compact chevron or load button: as wide as that space leaves it, centred on an idle tick.
const COMPACT_NAV_BUTTON_PX: f32 = 12.0;

/// Where the minimap's controls sit and how far they reach. A compact minimap keeps every
/// control a pointer can press beside the messages' text.
#[derive(Clone, Copy, Debug, PartialEq)]
struct RailGeometry {
    left: f32,
    hit: f32,
    nav: f32,
    nav_left: f32,
    load_left: f32,
}

impl RailGeometry {
    fn new(compact: bool) -> Self {
        if compact {
            let nav_left = IDLE_TICK_WIDTH_PX / 2.0 - COMPACT_NAV_BUTTON_PX / 2.0;
            Self {
                left: COMPACT_RAIL_LEFT_PX,
                hit: COMPACT_RAIL_END_PX - COMPACT_RAIL_LEFT_PX,
                nav: COMPACT_NAV_BUTTON_PX,
                nav_left,
                load_left: nav_left,
            }
        } else {
            Self {
                left: RAIL_LEFT_PX,
                hit: RAIL_HIT_PX,
                nav: NAV_BUTTON_PX,
                nav_left: NAV_BUTTON_LEFT_PX,
                load_left: 0.0,
            }
        }
    }

    /// The farthest right, from the thread's left edge, that any control reaches.
    #[cfg(test)]
    fn reach(self) -> f32 {
        self.left + self.hit.max(self.nav_left.max(self.load_left) + self.nav)
    }

    /// The farthest left, from the thread's left edge, that any control reaches.
    #[cfg(test)]
    fn start(self) -> f32 {
        self.left + self.nav_left.min(self.load_left).min(0.0)
    }
}

/// Draws a control that stays over the timeline above the rest of the thread. Under a narrow
/// window's side cards (`under_side_cards`) it is drawn in the thread's own order instead: a
/// deferred draw would come out on top of the cards and take their presses.
fn float_over_timeline(control: gpui_kit::Div, under_side_cards: bool) -> AnyElement {
    if under_side_cards {
        control.into_any_element()
    } else {
        conn_ui::overlay::deferred(control)
            .with_priority(2)
            .into_any_element()
    }
}

/// Where the minimap is drawn.
#[derive(Clone, Copy, Debug)]
pub(super) struct TocPlace {
    /// Beside the messages' text, in a thread without room for it beside the composer.
    pub(super) compact: bool,
    /// Under a narrow window's side cards (`ChatView::set_under_side_cards`).
    pub(super) under_side_cards: bool,
}

/// Renders Conn's subtle left-edge `TimelineMinimap` with fisheye tick wave and floating preview card.
/// A `compact` minimap sits beside the messages' text and magnifies its ticks only while hovered,
/// so at rest it never covers the messages. With less height than its ticks need, they move closer
/// together.
pub(super) fn render_toc_overlay(
    toc: &[TocEntry],
    partial: bool,
    active_toc_idx: Option<usize>,
    hovered_slot: Option<usize>,
    place: TocPlace,
    tokens: &Tokens,
    cx: &mut Context<'_, ChatView>,
) -> Option<AnyElement> {
    let TocPlace {
        compact,
        under_side_cards,
    } = place;
    let rail = RailGeometry::new(compact);
    if toc.len() < 2 {
        // A work-heavy page may contain no prompts. Keep the whole-thread index reachable.
        return partial.then(|| {
            float_over_timeline(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(rail.left + rail.load_left))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .id("chat-toc-load")
                            .test_support()
                            .a11y_button("chat.toc.load", "Show all prompts")
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .size(px(rail.nav))
                            .child(icons::icon(
                                "superhero/chevron-up.svg",
                                11.0,
                                hsla(tokens.muted_foreground),
                            ))
                            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                                if *hovered {
                                    view.request_outline(cx);
                                }
                            }))
                            .on_click(cx.listener(|view, _, _, cx| view.request_outline(cx))),
                    ),
                under_side_cards,
            )
        });
    }

    let sampled = sample_tick_indices(toc.len(), active_toc_idx);
    let active_slot = active_toc_idx.and_then(|idx| sampled.iter().position(|&s| s == idx));
    let resolved_hover = hovered_slot.filter(|&slot| slot < sampled.len());
    // Fisheye centers on hovered tick while scrubbing, or subtly on the active in-view tick at rest
    // (not in a compact minimap, whose gutter holds only idle ticks).
    let wave_center = resolved_hover.or(active_slot.filter(|_| !compact));

    let fg = hsla(tokens.foreground);
    let muted = hsla(tokens.muted_foreground);
    let spine_color = hsla_alpha(tokens.border, 0.16);
    let tick_idle = hsla_alpha(tokens.muted_foreground, 0.25);
    let tick_near = hsla_alpha(tokens.muted_foreground, 0.42);
    let tick_focus = hsla_alpha(tokens.muted_foreground, 0.65);
    let tick_in_view = hsla_alpha(tokens.foreground, 0.58);
    let hover_bg = hsla(tokens.shell_highlight);

    let prev_item = active_toc_idx
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| toc.get(i))
        .map(|e| e.entry_id.clone());
    let next_item = active_toc_idx
        .and_then(|i| toc.get(i + 1))
        .map(|e| e.entry_id.clone());

    let nav_btn = |id: &'static str,
                   ax_id: &'static str,
                   label: &'static str,
                   icon_path: &'static str,
                   target: Option<String>,
                   cx: &mut Context<'_, ChatView>| {
        let mut btn = div()
            .id(id)
            .test_support()
            .a11y_button(ax_id, label)
            // Centre the chevron over an idle tick (`x = 0..8`), not over the 30px rail (#312).
            .ml(px(rail.nav_left))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(rail.nav))
            .rounded(px(6.0))
            .child(icons::icon(
                icon_path,
                11.0,
                if target.is_some() {
                    hsla_alpha(tokens.muted_foreground, 0.55)
                } else {
                    hsla_alpha(tokens.muted_foreground, 0.18)
                },
            ));
        if let Some(item_idx) = target {
            btn = btn
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.jump_to_prompt(&item_idx, cx);
                }));
        }
        btn
    };

    let rail_height = (sampled.len() as f32) * TICK_ROW_HEIGHT_PX;
    let mut ticks_stack = div()
        .id("chat-toc-rail")
        .test_support()
        .a11y(
            gpui_kit::Role::Navigation,
            "chat.toc",
            format!("Message minimap ({} turns)", toc.len()),
        )
        .relative()
        .flex()
        .flex_col()
        .items_start()
        .w(px(rail.hit))
        .h(px(rail_height))
        .min_h_0()
        .child(
            // Subtle 1px vertical guide behind the ticks (matching `left-3 w-px bg-border/15`).
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(4.0))
                .w(px(1.0))
                .bg(spine_color),
        );

    for (slot, &toc_idx) in sampled.iter().enumerate() {
        let entry = &toc[toc_idx];
        let is_in_view = active_toc_idx == Some(toc_idx);
        let is_hovered = resolved_hover == Some(slot);
        let distance = wave_center.map(|center| center.abs_diff(slot));
        let bar_w = tick_width_for_distance(distance);
        let bar_color = if is_hovered {
            tick_focus
        } else if is_in_view {
            tick_in_view
        } else if matches!(distance, Some(1)) {
            tick_near
        } else {
            tick_idle
        };
        let prompt_id = entry.entry_id.clone();

        ticks_stack = ticks_stack.child(
            div()
                .id(SharedString::from(format!(
                    "chat-toc-tick-{}",
                    entry.turn_number
                )))
                .test_support()
                .a11y_button(
                    SharedString::from(format!("chat.toc.tick.{}", entry.turn_number)),
                    format!("Turn {}: {}", entry.turn_number, entry.preview),
                )
                .aria_selected(is_in_view)
                .flex()
                .flex_row()
                .items_center()
                .justify_start()
                .w(px(rail.hit))
                .h(px(TICK_ROW_HEIGHT_PX))
                .min_h_0()
                .cursor_pointer()
                .on_hover(cx.listener(move |view, hovered, _, cx| {
                    view.set_toc_hovered_slot(slot, *hovered, cx);
                }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |view, _, _, cx| {
                    view.jump_to_prompt(&prompt_id, cx);
                }))
                .child(
                    // Web's strip: `transition-transform duration-150` (ease `cubic-bezier(.4,0,.2,1)`).
                    // A critically damped spring settles in about the same 150 ms and, unlike a
                    // timed tween, picks up from the current length when the target changes mid-flight.
                    div().h(px(2.0)).rounded_full().bg(bar_color).with_spring(
                        SharedString::from(format!("chat-toc-bar-{}", entry.turn_number)),
                        SpringAnimation::new(TICK_SPRING).to(bar_w),
                        |bar, width| bar.w(px(width)),
                    ),
                ),
        );
    }

    // Floating single-message preview card positioned directly beside the hovered tick.
    if let Some(slot) = resolved_hover
        && let Some(&toc_idx) = sampled.get(slot)
        && let Some(entry) = toc.get(toc_idx)
    {
        let popover_bg = hsla(tokens.popover);
        let border = hsla(tokens.shell_inner_border);
        let tick_top = slot as f32 * TICK_ROW_HEIGHT_PX;
        let card_top = (tick_top - 14.0).clamp(0.0, (rail_height - 36.0).max(0.0));

        let mut card = div()
            .id("chat-toc-preview")
            .absolute()
            .left(px(34.0))
            // Placed from its tick, which a rail short of height moves.
            .top(gpui_kit::relative(tick_top / rail_height))
            .mt(px(card_top - tick_top))
            .w(px(300.0))
            .rounded(px(12.0))
            .bg(popover_bg)
            .border_1()
            .border_color(border)
            .shadow_md()
            .px(px(12.0))
            .py(px(9.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .occlude()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(BODY_FONT_PX))
                    .line_height(px(20.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg)
                    .child(entry.preview.clone()),
            );

        if let Some(ref reply) = entry.assistant_preview {
            card = card.child(
                div()
                    .w_full()
                    .min_w_0()
                    .max_h(px(40.0))
                    .overflow_hidden()
                    .text_size(px(12.5))
                    .line_height(px(18.0))
                    .text_color(muted)
                    .child(reply.clone()),
            );
        }

        ticks_stack = ticks_stack.child(card);
    }

    let column = div()
        .id("chat-toc-column")
        .flex()
        .flex_col()
        .min_h_0()
        .items_start()
        .gap(px(6.0))
        .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
            if *hovered {
                view.request_outline(cx);
            } else {
                view.clear_toc_hover(cx);
            }
        }))
        .child(nav_btn(
            "chat-toc-prev",
            "chat.toc.prev",
            "Previous turn",
            "superhero/chevron-up.svg",
            prev_item,
            cx,
        ))
        .child(ticks_stack)
        .child(nav_btn(
            "chat-toc-next",
            "chat.toc.next",
            "Next turn",
            "superhero/chevron-down.svg",
            next_item,
            cx,
        ));

    Some(float_over_timeline(
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(rail.left))
            .flex()
            .flex_col()
            .justify_center()
            .child(column),
        under_side_cards,
    ))
}

/// Renders the compact `↓ Latest` capsule when scrolled up away from the tail.
pub(super) fn render_scroll_to_bottom_pill(
    under_side_cards: bool,
    tokens: &Tokens,
    cx: &mut Context<'_, ChatView>,
) -> AnyElement {
    // Match the raised floating control chrome of the sidebar search field and header action
    // groups (`shell_control_raised` fill with crisp `shell_divider_header` border, firming up
    // to `shell_control_raised_border` on hover).
    let bg = hsla(tokens.shell_control_raised);
    let border = hsla(tokens.shell_divider_header);
    let hover_border = hsla(tokens.shell_control_raised_border);
    let fg = hsla(tokens.foreground);
    let muted = hsla(tokens.muted_foreground);

    float_over_timeline(
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(px(12.0))
            .flex()
            .flex_row()
            .justify_center()
            .child(
                div()
                    .id("chat-scroll-to-bottom")
                    .test_support()
                    .a11y_button("chat.scroll-to-bottom", "Jump to latest message")
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(28.0))
                    .px(px(11.0))
                    .rounded_full()
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .shadow_md()
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .line_height(px(16.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg)
                    .hover(move |s| s.border_color(hover_border))
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.scroll_to_latest(cx);
                    }))
                    .child(icons::icon("superhero/chevron-down.svg", 12.0, muted))
                    .child("Latest"),
            ),
        under_side_cards,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_ticks_keeps_all_when_small_and_preserves_endpoints_and_active_when_large() {
        assert_eq!(sample_tick_indices(5, Some(2)), vec![0, 1, 2, 3, 4]);

        let sampled = sample_tick_indices(120, Some(37));
        assert_eq!(sampled.first().copied(), Some(0));
        assert_eq!(sampled.last().copied(), Some(119));
        assert!(sampled.contains(&37), "active turn must be visible on rail");
        assert!(sampled.len() <= MAX_VISIBLE_TICKS);
    }

    /// The tick spring is critically damped (no overshoot) and twice as fast as web's 150ms:
    /// natural frequency 54 rad/s, damping ratio 1.
    #[test]
    fn tick_spring_is_critically_damped_and_75ms() {
        let (omega, zeta) = TICK_SPRING.canonical();
        assert!((omega - 54.0).abs() < 1e-3);
        assert!((zeta - 1.0).abs() < 1e-3);
        // A critically damped spring is within 2% of its target after about 4 / omega seconds.
        assert!(4.0 / omega < 0.08);
    }

    /// The chevron's centre sits over the centre of an idle tick.
    #[test]
    fn nav_chevron_is_centred_on_an_idle_tick() {
        assert_eq!(IDLE_TICK_WIDTH_PX, tick_width_for_distance(None));
        let chevron_centre = NAV_BUTTON_LEFT_PX + NAV_BUTTON_PX / 2.0;
        assert_eq!(chevron_centre, tick_width_for_distance(None) / 2.0);
    }

    /// A compact minimap's ticks, chevrons and load button end before the messages' text, the
    /// chevrons still centred on an idle tick; the regular one keeps its 30px rows.
    #[test]
    fn a_compact_minimap_keeps_its_controls_beside_the_text() {
        let compact = RailGeometry::new(true);
        assert_eq!(compact.reach(), COMPACT_RAIL_END_PX);
        let text = super::super::COLUMN_INSET_PX + super::super::COMPOSER_TEXT_PX;
        assert!(compact.reach() < text);
        // The whole one ends before the composer of the narrowest thread that shows it.
        assert!(RailGeometry::new(false).reach() < super::super::MINIMAP_GUTTER_PX);
        // The thread's content starts inside its card's edge; the gap is dragged from outside it.
        let grab = crate::shell::GAP_GRAB_PX - crate::shell::CARD_EDGE_PX;
        for rail in [compact, RailGeometry::new(false)] {
            assert!(rail.start() >= grab, "{rail:?} leaves the gap's strip free");
        }
        assert_eq!(
            compact.nav_left + compact.nav / 2.0,
            tick_width_for_distance(None) / 2.0
        );
        assert_eq!(RailGeometry::new(false).hit, 30.0);
    }

    #[test]
    fn fisheye_tick_widths_match_conn_curve() {
        assert_eq!(tick_width_for_distance(Some(0)), 24.0);
        assert_eq!(tick_width_for_distance(Some(1)), 16.0);
        assert_eq!(tick_width_for_distance(Some(2)), 10.0);
        assert_eq!(tick_width_for_distance(Some(3)), 8.0);
        assert_eq!(tick_width_for_distance(None), 8.0);
    }
}
