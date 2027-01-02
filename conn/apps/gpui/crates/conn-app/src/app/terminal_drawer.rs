//! The terminal drawer under the chat (`ThreadTerminalDrawer.tsx`): Conn hosts the terminal as a
//! bottom sheet in the chat card, with a drag handle on its top edge.

use conn_theme::Tokens;
use gpui_kit::component::v_flex;
use gpui_kit::{
    Context, CursorStyle, Entity, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, ParentElement as _, Styled as _, TestSupportExt as _, div, px,
};

use super::ConnMacApp;
use crate::a11y::ConnA11yExt as _;
use crate::panels::terminal::TerminalPanel;
use crate::shell::CARD_EDGE_PX;
use conn_ui::chrome;

/// The drag handle straddles the drawer's top edge (`h-1.5` in Conn).
const RESIZE_HANDLE_PX: f32 = 6.0;

/// Renders the drawer: a divider line, the drag handle, and the terminal at `height`.
pub(crate) fn render_terminal_drawer(
    terminal: &Entity<TerminalPanel>,
    height: f32,
    tokens: &Tokens,
    cx: &mut Context<'_, ConnMacApp>,
) -> impl IntoElement + use<> {
    let handle = div()
        .id("terminal-drawer-resize")
        .a11y_group("shell.terminal-drawer.resize", "Resize terminal drawer")
        .test_support()
        .absolute()
        .top(px(-RESIZE_HANDLE_PX / 2.0))
        .left_0()
        .right_0()
        .h(px(RESIZE_HANDLE_PX))
        // Only the pointer's shape shows it.
        .cursor(CursorStyle::ResizeUpDown)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|app, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if event.click_count >= 2 {
                    app.reset_terminal_drawer_height(cx);
                } else {
                    let height = f32::from(window.viewport_size().height);
                    app.begin_terminal_drawer_drag(f32::from(event.position.y), height, cx);
                }
            }),
        );

    div()
        .id("terminal-drawer")
        .a11y_group("shell.terminal-drawer", "Terminal drawer")
        .test_support()
        .relative()
        .flex_shrink_0()
        // The terminal's insets count from the painted card, so the drawer covers its edge too.
        .mx(px(-CARD_EDGE_PX))
        .mb(px(-CARD_EDGE_PX))
        .h(px(height))
        .border_t_1()
        .border_color(chrome::bar_line(tokens))
        .child(v_flex().size_full().child(terminal.clone()))
        .child(handle)
}
