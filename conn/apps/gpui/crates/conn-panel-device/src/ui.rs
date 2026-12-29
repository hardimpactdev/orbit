//! Shared Conn-exact UI primitives for the Device surface.
//!
//! All colors come strictly from [`conn_theme::Tokens`] and every icon uses
//! `superhero/*.svg` through [`conn_ui::icons::superhero_icon`].

use conn_theme::{Appearance, Tokens};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, BoxShadow, ClickEvent, Div, ElementId, Entity, FontWeight, Hsla,
    InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString, Stateful, Styled,
    Window, div, point, px,
};

use super::layout::{Kind, Palette, large_tile, platform_icon};
use conn_client::device_hub::DevicePlatform;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{
    self, BarButtonState, CONTROL_RADIUS_PX, ConnTooltipExt as _, FloatingSurfaceExt as _,
    XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use conn_ui::theme::MONO_FONT;
use gpui_kit::TestSupportExt as _;

/// The AX id of a Device control from its element id: `panel.device.<slug>`.
fn ax_id_for(id: &ElementId) -> SharedString {
    let raw = match id {
        ElementId::Name(name) => name.to_string(),
        other => format!("{other:?}"),
    };
    let mut slug = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    SharedString::from(format!("panel.device.{}", slug.trim_matches('-')))
}

/// `Button size="sm"` (`sm:h-7` = 28px, `text-sm` = 14/20, `gap-1.5` = 6px, `px-[9px]`).
pub(super) const SM_BUTTON_HEIGHT_PX: f32 = 28.0;
pub(super) const SM_TEXT_PX: f32 = 14.0;
pub(super) const SM_LINE_HEIGHT_PX: f32 = 20.0;
/// `Button size="xs"` (`sm:h-6` = 24px, `text-xs` = 12/16).
pub(super) const XS_BUTTON_HEIGHT_PX: f32 = 24.0;
pub(super) const PILL_RADIUS_PX: f32 = 9999.0;

/// Conn `Button variant="outline" size="sm"`.
pub(super) fn outline_sm_button(
    id: impl Into<ElementId>,
    icon_path: Option<&'static str>,
    label: impl Into<SharedString>,
    tokens: &Tokens,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let id: ElementId = id.into();
    let label: SharedString = label.into();
    let ax_id = ax_id_for(&id);
    let (bg, hover_bg) = outline_fills(tokens);
    let shadow = outline_shadow(tokens);
    let mut button = h_flex()
        .id(id)
        .a11y_button(ax_id, label.clone())
        .flex_shrink_0()
        .h(px(SM_BUTTON_HEIGHT_PX))
        .px(px(9.0))
        .gap(px(6.0))
        .items_center()
        .justify_center()
        .rounded(px(CONTROL_RADIUS_PX))
        .bg(bg)
        .border_1()
        .border_color(to_hsla(tokens.input))
        .text_size(px(SM_TEXT_PX))
        .line_height(px(SM_LINE_HEIGHT_PX))
        .font_weight(FontWeight::MEDIUM)
        .text_color(to_hsla(tokens.foreground));

    if let Some(shadow) = shadow
        && !disabled
    {
        button = button.shadow(vec![shadow]);
    }
    if let Some(path) = icon_path {
        button = button.child(superhero_icon(path, 16.0, to_hsla(tokens.muted_foreground)));
    }
    button = button.child(label);

    if disabled {
        button.opacity(0.64)
    } else {
        button
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(on_click)
    }
}

/// Conn `Button variant="outline" size="xs"` (`h-6 px-[7px] text-xs`).
pub(super) fn outline_xs_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tokens: &Tokens,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let id: ElementId = id.into();
    let label: SharedString = label.into();
    let ax_id = ax_id_for(&id);
    let (bg, hover_bg) = outline_fills(tokens);
    let button = h_flex()
        .id(id)
        .a11y_button(ax_id, label.clone())
        .flex_shrink_0()
        .h(px(XS_BUTTON_HEIGHT_PX))
        .px(px(7.0))
        .gap(px(4.0))
        .items_center()
        .justify_center()
        .rounded(px(CONTROL_RADIUS_PX))
        .bg(bg)
        .border_1()
        .border_color(to_hsla(tokens.input))
        .text_size(px(XS_TEXT_PX))
        .line_height(px(XS_LINE_HEIGHT_PX))
        .font_weight(FontWeight::MEDIUM)
        .text_color(to_hsla(tokens.foreground))
        .child(label);
    if disabled {
        button.opacity(0.64)
    } else {
        button
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(on_click)
    }
}

/// Compact bordered input (`Input size="compact"`).
pub(super) fn compact_input(
    state: &Entity<InputState>,
    mono: bool,
    tokens: &Tokens,
    disabled: bool,
) -> Div {
    let mut box_el = h_flex()
        .flex_1()
        .min_w_0()
        .h(px(SM_BUTTON_HEIGHT_PX))
        .items_center()
        .rounded(px(CONTROL_RADIUS_PX))
        .bg(to_hsla(tokens.shell_field))
        .border_1()
        .border_color(to_hsla(tokens.input))
        .px(px(8.0))
        .text_size(px(XS_TEXT_PX))
        .text_color(to_hsla(tokens.foreground));
    if mono {
        box_el = box_el.font_family(SharedString::from(MONO_FONT));
    }
    if disabled {
        box_el = box_el.opacity(0.64);
    }
    box_el.child(
        div().flex_1().min_w_0().child(
            Input::new(state)
                .appearance(false)
                .text_size(px(XS_TEXT_PX)),
        ),
    )
}

/// Where a floating `dropdown-glass` menu opens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum MenuAnchor {
    /// Opens below the trigger, aligned to its right edge (`top: trigger_h + 4px`, `right: 0`).
    BelowEnd(f32),
    /// Opens below the trigger, aligned to its left edge (`top: trigger_h + 4px`, `left: 0`).
    BelowStart(f32),
}

/// A menu row with an optional leading icon and destructive tone.
pub(super) struct DeviceMenuRow {
    pub(super) id: SharedString,
    pub(super) label: SharedString,
    pub(super) icon: Option<&'static str>,
    /// Muted text after the label.
    pub(super) detail: Option<SharedString>,
    /// The row turns something on and off, and says which it is also while off.
    pub(super) checkbox: bool,
    pub(super) checked: bool,
    pub(super) destructive: bool,
    pub(super) on_select: Box<dyn Fn(&mut Window, &mut App)>,
}

pub(super) enum DeviceMenuEntry {
    Row(DeviceMenuRow),
    Separator,
}

/// A longer menu scrolls (a fleet may list many targets).
const MENU_MAX_HEIGHT_PX: f32 = 360.0;

pub(super) fn device_dropdown_menu(
    id: impl Into<ElementId>,
    tokens: &Tokens,
    entries: Vec<DeviceMenuEntry>,
    anchor: MenuAnchor,
) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let destructive_fg = to_hsla(tokens.destructive_foreground);
    let highlight = to_hsla(tokens.shell_highlight);
    let checked_bg = chrome::alpha(tokens.foreground, 0.08);
    let divider = chrome::alpha(tokens.foreground, 0.08);
    let shadow = dropdown_shadow(tokens);

    let mut list = div()
        .id(id)
        .flex()
        .flex_col()
        .min_w(px(164.0))
        .max_w(px(260.0))
        .max_h(px(MENU_MAX_HEIGHT_PX))
        .overflow_y_scroll()
        .p(px(4.0))
        .rounded(px(12.0))
        .bg(to_hsla(tokens.popover))
        .border_1()
        .border_color(divider)
        .shadow(vec![shadow])
        .floating_surface();

    for entry in entries {
        match entry {
            DeviceMenuEntry::Separator => {
                list = list.child(div().mx(px(8.0)).my(px(4.0)).h(px(1.0)).bg(divider));
            }
            DeviceMenuEntry::Row(row) => {
                let on_select = row.on_select;
                let text_color = if row.destructive { destructive_fg } else { fg };
                let icon_color = if row.destructive {
                    destructive_fg
                } else {
                    muted
                };
                let ax_id = ax_id_for(&row.id.clone().into());
                let ax_label = match &row.detail {
                    Some(detail) => SharedString::from(format!("{}, {detail}", row.label)),
                    None => row.label.clone(),
                };
                let item = h_flex().id(row.id);
                let item = if row.checkbox {
                    item.a11y(gpui_kit::Role::MenuItemCheckBox, ax_id, ax_label)
                        .aria_toggled(row.checked.into())
                } else {
                    item.a11y(gpui_kit::Role::MenuItem, ax_id, ax_label)
                        .aria_selected(row.checked)
                };
                let mut item = item
                    .w_full()
                    .min_h(px(28.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .gap(px(8.0))
                    .items_center()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .text_size(px(SM_TEXT_PX))
                    .line_height(px(SM_LINE_HEIGHT_PX))
                    .text_color(text_color)
                    .when(row.checked && !row.checkbox, |el| el.bg(checked_bg))
                    .hover(move |s| s.bg(highlight))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        on_select(window, cx);
                    });
                if let Some(icon) = row.icon {
                    item = item.child(superhero_icon(icon, 14.0, icon_color));
                }
                item = item.child(div().min_w_0().flex_1().truncate().child(row.label));
                if let Some(detail) = row.detail {
                    item = item.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(XS_TEXT_PX))
                            .text_color(muted)
                            .child(detail),
                    );
                }
                if row.checked {
                    item = item.child(superhero_icon("superhero/check.svg", 12.0, fg));
                }
                list = list.child(item.test_support());
            }
        }
    }

    let positioned = match anchor {
        MenuAnchor::BelowEnd(h) => div().absolute().top(px(h + 4.0)).right(px(0.0)).child(list),
        MenuAnchor::BelowStart(h) => div().absolute().top(px(h + 4.0)).left(px(0.0)).child(list),
    };
    conn_ui::overlay::deferred(positioned)
        .with_priority(3)
        .into_any_element()
}

/// Whether a bar's button takes a press.
pub(super) const fn enabled(yes: bool) -> BarButtonState {
    if yes {
        BarButtonState::Idle
    } else {
        BarButtonState::Disabled
    }
}

/// An icon in a bar's container, in a row's, or bare in a heading. `label` is its name and its tooltip.
pub(super) fn icon_button(
    id: impl Into<SharedString>,
    ax_id: impl Into<SharedString>,
    icon: &'static str,
    label: impl Into<SharedString>,
    tokens: &Tokens,
    state: BarButtonState,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let label = label.into();
    icon_button_untipped(id, ax_id, icon, label.clone(), tokens, state, on_click)
        .conn_tooltip(label, tokens)
}

/// [`icon_button`] for a caller whose tooltip says more than the name.
pub(super) fn icon_button_untipped(
    id: impl Into<SharedString>,
    ax_id: impl Into<SharedString>,
    icon: &'static str,
    label: impl Into<SharedString>,
    tokens: &Tokens,
    state: BarButtonState,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let id = id.into();
    chrome::bar_button(id.clone(), tokens, state)
        .a11y_button(ax_id, label)
        .when(state != BarButtonState::Disabled, |el| {
            el.on_click(on_click)
        })
        .child(chrome::bar_icon(id, icon, tokens, state))
}

/// A spinner in the place of the [`icon_button`] whose work is under way. It takes no press and is not dimmed.
pub(super) fn busy_button(
    id: impl Into<SharedString>,
    ax_id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    tokens: &Tokens,
) -> Stateful<Div> {
    let state = BarButtonState::Disabled;
    icon_button(
        id,
        ax_id,
        "superhero/spinner.svg",
        label,
        tokens,
        state,
        |_, _, _| {},
    )
    .opacity(1.0)
}

/// A bar's button that stands on the bar itself, as high as the containers and with their corners.
pub(super) fn loose(button: Stateful<Div>) -> Stateful<Div> {
    button
        .h(px(chrome::BAR_CONTROL_PX))
        .min_w(px(chrome::BAR_CONTROL_PX))
        .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
}

/// Stage for [`device_loading_view`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoadingStage {
    Opening,
    Stream,
}

/// A device that is not there yet: its platform's tile, name and place over what happens now.
#[expect(clippy::too_many_arguments, reason = "each is one line of the view")]
pub(super) fn device_loading_view(
    tokens: &Tokens,
    platform: DevicePlatform,
    name: impl Into<SharedString>,
    description: Option<SharedString>,
    stage: LoadingStage,
    message: impl Into<SharedString>,
    is_error: bool,
    action: Option<AnyElement>,
) -> Div {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);

    let mut title_block = v_flex().items_center().gap(px(4.0)).child(
        div()
            .text_size(px(SM_TEXT_PX))
            .line_height(px(SM_LINE_HEIGHT_PX))
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .child(name.into()),
    );
    if let Some(desc) = description.filter(|d| !d.is_empty()) {
        title_block = title_block.child(
            div()
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .text_color(muted)
                .child(desc),
        );
    }

    let message: SharedString = message.into();
    let mut status_row = h_flex()
        .id("device-loading-status")
        .a11y(
            if is_error {
                gpui_kit::Role::Alert
            } else {
                gpui_kit::Role::Status
            },
            "panel.device.loading-status",
            message.clone(),
        )
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .text_size(px(XS_TEXT_PX))
        .line_height(px(XS_LINE_HEIGHT_PX))
        .text_color(if is_error {
            to_hsla(tokens.destructive_foreground)
        } else {
            muted
        });
    if !is_error {
        status_row = status_row.child(superhero_icon("superhero/spinner.svg", 14.0, muted));
    }
    status_row = status_row.child(message);

    let mut inner = v_flex()
        .max_w(px(384.0))
        .items_center()
        .gap(px(12.0))
        .child(large_tile(
            &Palette::of(tokens),
            platform_icon(platform),
            Kind::Device(platform),
        ))
        .child(title_block)
        .child(status_row.test_support());

    if let Some(action) = action {
        inner = inner.child(action);
    }

    if !is_error {
        let active_bar = chrome::alpha(tokens.foreground, 0.60);
        let idle_bar = to_hsla(tokens.muted);
        inner = inner.child(
            h_flex()
                .w(px(96.0))
                .gap(px(4.0))
                .child(
                    div()
                        .h(px(4.0))
                        .flex_1()
                        .rounded(px(PILL_RADIUS_PX))
                        .bg(active_bar),
                )
                .child(div().h(px(4.0)).flex_1().rounded(px(PILL_RADIUS_PX)).bg(
                    if stage == LoadingStage::Stream {
                        active_bar
                    } else {
                        idle_bar
                    },
                )),
        );
    }

    div()
        .flex()
        .flex_1()
        .min_h_0()
        .size_full()
        .items_center()
        .justify_center()
        .px(px(24.0))
        .py(px(40.0))
        .child(inner)
}

fn outline_fills(tokens: &Tokens) -> (Hsla, Hsla) {
    match tokens.appearance {
        Appearance::Light => (
            to_hsla(tokens.popover),
            chrome::alpha(tokens.shell_highlight, 0.50),
        ),
        Appearance::Dark => (
            chrome::alpha(tokens.input, 0.32),
            chrome::alpha(tokens.input, 0.64),
        ),
    }
}

fn outline_shadow(tokens: &Tokens) -> Option<BoxShadow> {
    match tokens.appearance {
        Appearance::Light => Some(BoxShadow {
            color: gpui_kit::hsla(0.0, 0.0, 0.0, 0.05),
            offset: point(px(0.0), px(1.0)),
            blur_radius: px(2.0),
            spread_radius: px(0.0),
            inset: false,
        }),
        Appearance::Dark => None,
    }
}

pub(super) fn dropdown_shadow(tokens: &Tokens) -> BoxShadow {
    let (offset_y, blur, alpha) = match tokens.appearance {
        Appearance::Dark => (18.0, 44.0, 0.80),
        Appearance::Light => (16.0, 40.0, 0.55),
    };
    BoxShadow {
        color: gpui_kit::hsla(0.0, 0.0, 0.0, alpha),
        offset: point(px(0.0), px(offset_y)),
        blur_radius: px(blur),
        spread_radius: px(-18.0),
        inset: false,
    }
}
