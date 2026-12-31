//! The menu a right click on a panel's tab opens, over a thread and in a window of its own, and
//! how a press beside an open menu closes it ([`MenuPlace`]).

use std::cell::Cell;
use std::rc::Rc;

use conn_theme::Tokens;
use conn_ui::chrome::{
    BAR_BUTTON_RADIUS_PX, FloatingSurfaceExt as _, MENU_ROW_HEIGHT_PX, UI_LINE_HEIGHT_PX,
    UI_TEXT_PX, XS_TEXT_PX, hover_fill, menu_surface,
};
use gpui_kit::TestSupportExt as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Bounds, DispatchPhase, Div, MouseButton, MouseDownEvent, Pixels, Point,
    SharedString, Window, canvas, div, px,
};

use super::color::to_hsla;
use super::header::superhero_icon;
use crate::a11y::ConnA11yExt as _;

const MIN_WIDTH_PX: f32 = 184.0;
const MAX_WIDTH_PX: f32 = 320.0;
const ICON_PX: f32 = 16.0;

/// Where a window's open menu is, and the button that opens it. The window's root asks it about each
/// press ([`Self::closed_by_press_beside`]).
#[derive(Clone, Default)]
pub(crate) struct MenuPlace {
    menu: Rc<Cell<Bounds<Pixels>>>,
    trigger: Rc<Cell<Bounds<Pixels>>>,
}

impl MenuPlace {
    /// `menu`, and it is known where it is.
    pub(crate) fn menu(&self, menu: impl IntoElement) -> Div {
        holding(&self.menu, menu)
    }

    /// `trigger`, which opens and closes the menu itself, and it is known where it is.
    pub(crate) fn trigger(&self, trigger: impl IntoElement) -> Div {
        holding(&self.trigger, trigger)
    }

    /// For the root of the window, while a menu is open: a press beside the menu and its trigger
    /// calls `close`. It is seen before any content, which may keep it or cover the root, and goes
    /// on to that content.
    pub(crate) fn closed_by_press_beside(&self, close: impl Fn(&mut App) + 'static) -> AnyElement {
        let place = self.clone();
        canvas(
            |_, _, _| {},
            move |_, (), window, _| {
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                    let on = |bounds: &Cell<Bounds<Pixels>>| bounds.get().contains(&event.position);
                    if phase == DispatchPhase::Capture && !on(&place.menu) && !on(&place.trigger) {
                        close(cx);
                    }
                });
            },
        )
        .absolute()
        .size_0()
        .into_any_element()
    }
}

fn holding(place: &Rc<Cell<Bounds<Pixels>>>, child: impl IntoElement) -> Div {
    let place = Rc::clone(place);
    div()
        .flex_shrink_0()
        .on_children_prepainted(move |children, _, _| {
            if let Some(bounds) = children.first() {
                place.set(*bounds);
            }
        })
        .child(child)
}

/// One row of the menu.
pub(crate) struct TabMenuItem {
    /// What its accessibility id ends with.
    pub(crate) id: SharedString,
    pub(crate) label: SharedString,
    /// Muted, at the row's end.
    pub(crate) note: Option<SharedString>,
    pub(crate) icon: &'static str,
    pub(crate) separator_before: bool,
    pub(crate) on_press: Rc<dyn Fn(&mut Window, &mut App)>,
}

/// Renders the menu at `at`, in the window that shows the tab. `on_dismiss` closes it, for a choice
/// and a press on a sheet; for a press beside it, the window's root does ([`MenuPlace`]).
pub(crate) fn render_tab_menu(
    items: Vec<TabMenuItem>,
    at: Point<Pixels>,
    tokens: &Tokens,
    place: &MenuPlace,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_dismiss = Rc::new(on_dismiss);
    let fg = to_hsla(tokens.popover_foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let line = to_hsla(tokens.foreground.with_alpha(0.08));
    let hover = hover_fill(tokens);
    let mut list = menu_surface("panel-tab-menu".into(), tokens)
        .test_support()
        .a11y(gpui_kit::Role::Menu, "panel.tab-menu", "Tab actions")
        .min_w(px(MIN_WIDTH_PX))
        .max_w(px(MAX_WIDTH_PX))
        .dismissed_by_press_on_sheet({
            let on_dismiss = on_dismiss.clone();
            move |window, cx| on_dismiss(window, cx)
        });
    for item in items {
        if item.separator_before {
            list = list.child(div().mx(px(-4.0)).my(px(4.0)).h(px(1.0)).bg(line));
        }
        let on_dismiss = on_dismiss.clone();
        list = list.child(
            div()
                .id(SharedString::from(format!("panel-tab-menu-{}", item.id)))
                .test_support()
                .a11y(
                    gpui_kit::Role::MenuItem,
                    format!("panel.tab-menu.{}", item.id),
                    item.label.clone(),
                )
                .flex()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .h(px(MENU_ROW_HEIGHT_PX))
                .px(px(8.0))
                .rounded(px(BAR_BUTTON_RADIUS_PX))
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    on_dismiss(window, cx);
                    (item.on_press)(window, cx);
                })
                .child(superhero_icon(item.icon, ICON_PX, muted))
                .child(div().flex_1().min_w_0().truncate().child(item.label))
                .children(item.note.map(|note| {
                    div()
                        .flex_shrink_0()
                        .text_size(px(XS_TEXT_PX))
                        .text_color(muted)
                        .child(note)
                })),
        );
    }
    conn_ui::overlay::deferred(
        gpui_kit::anchored()
            .position(at)
            .snap_to_window_with_margin(px(8.0))
            .child(place.menu(list)),
    )
    .with_priority(conn_ui::chrome::PANEL_MENU_LAYER_PRIORITY)
    .into_any_element()
}
