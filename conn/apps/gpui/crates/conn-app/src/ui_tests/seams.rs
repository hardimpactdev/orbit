//! Panel seam tests: drag to resize and double-click to reset.

use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, MouseButton, Pixels, Point, TestAppContext, px, size,
};

use crate::app::ConnMacApp;

use super::{
    TEST_WINDOW_WIDTH, click_row, mount_with_right_panel, release, render_twice, row_center,
};

// ---- the panel seams: drag to resize, double-click to reset ----

fn seam_x(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> Point<Pixels> {
    row_center(cx, window, label)
}

fn drag_seam(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    from: Point<Pixels>,
    dx: f32,
) -> Point<Pixels> {
    let to = Point {
        x: from.x + px(dx),
        y: from.y,
    };
    let held = Some(MouseButton::Left);
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(from, None, cx);
        window.pointer_down(from, MouseButton::Left, cx);
        window.render_frame(cx);
        window.pointer_move(to, held, cx);
        window.render_frame(cx);
    });
    to
}

fn layout_widths(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> (f32, f32) {
    cx.read(|cx| {
        let layout = app.read(cx).layout();
        (layout.sidebar_width, layout.right_panel_width)
    })
}

#[gpui_kit::test]
fn add_panel_menu_fits_at_the_right_window_edge(cx: &mut TestAppContext) {
    use conn_state::PanelSurface;

    let (window, app) = mount_with_right_panel(cx);
    let minimum = size(
        px(crate::MIN_WINDOW_WIDTH_PX),
        px(crate::MIN_WINDOW_HEIGHT_PX),
    );
    cx.simulate_window_resize(window, minimum);
    cx.run_until_parked();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            for n in 1..=8 {
                app.select_right_panel_surface(PanelSurface::File(format!("document-{n}.md")), cx);
            }
        });
    });
    click_row(cx, window, "Add panel tab", MouseButton::Left);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let trigger = window.find_by_label("Add panel tab").bounds();
        let menu = window.find_by_label("Add panel").bounds();
        let viewport = window.viewport_size();
        assert_eq!(viewport, minimum);
        assert!(trigger.left() + menu.size.width > viewport.width);
        assert!(
            menu.right() <= viewport.width - px(8.0),
            "{menu:?} in {viewport:?}"
        );
        assert!(menu.left() >= px(0.0) && menu.top() >= trigger.bottom());
        let last = window.find("right-panel-add-Device").bounds();
        assert!(last.bottom() <= viewport.height && last.right() <= menu.right());
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::File("document-8.md".into()))
        );
        // Browser is always offered, with or without a thread.
        window.click("right-panel-add-Browser", cx);
        assert!(
            matches!(
                app.read(cx).right_panel_tabs().active(),
                Some(PanelSurface::Browser(_))
            ),
            "the new Browser tab is shown"
        );
        assert!(window.try_find_by_label("Add panel").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn dragging_the_sidebar_seam_widens_the_sidebar_beside_an_open_right_panel(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_with_right_panel(cx);
    let (before, panel) = layout_widths(cx, &app);
    let seam = seam_x(cx, window, "Resize sidebar");
    let to = drag_seam(cx, window, seam, 60.0);
    let (during, _) = layout_widths(cx, &app);
    release(cx, window, to);
    let (after, panel_after) = layout_widths(cx, &app);
    assert!(
        (after - (before + 60.0)).abs() < 1.5,
        "the sidebar follows the pointer: {before} -> {after}"
    );
    assert_eq!(during, after, "and keeps that width on release");
    assert!(
        panel_after >= conn_state::RIGHT_PANEL_MIN_WIDTH && panel_after <= panel,
        "the right panel gives way only as far as it must: {panel} -> {panel_after}"
    );
}

#[gpui_kit::test]
fn dragging_the_sidebar_seam_stops_at_the_minimum_and_the_maximum(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    let seam = seam_x(cx, window, "Resize sidebar");
    let to = drag_seam(cx, window, seam, -600.0);
    release(cx, window, to);
    assert_eq!(layout_widths(cx, &app).0, conn_state::SIDEBAR_MIN_WIDTH);
    let seam = seam_x(cx, window, "Resize sidebar");
    let to = drag_seam(cx, window, seam, 1000.0);
    release(cx, window, to);
    let (sidebar, _) = layout_widths(cx, &app);
    assert!(
        sidebar <= conn_state::SIDEBAR_MAX_WIDTH && sidebar > conn_state::SIDEBAR_MIN_WIDTH,
        "it grows to the cap and no further: {sidebar}"
    );
}

#[gpui_kit::test]
fn double_clicking_a_seam_resets_its_width(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    let seam = seam_x(cx, window, "Resize sidebar");
    let to = drag_seam(cx, window, seam, 80.0);
    release(cx, window, to);
    assert_ne!(layout_widths(cx, &app).0, conn_state::SIDEBAR_DEFAULT_WIDTH);
    render_twice(cx, window);
    let seam = seam_x(cx, window, "Resize sidebar");
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(seam, None, cx);
        // The test pointer always reports one click; the second press of a double click says two.
        window.pointer_down(seam, MouseButton::Left, cx);
        window.pointer_up(seam, MouseButton::Left, cx);
        window.dispatch_event(
            gpui_kit::InputEvent::to_platform_input(gpui_kit::MouseDownEvent {
                button: MouseButton::Left,
                position: seam,
                modifiers: window.modifiers(),
                click_count: 2,
                first_mouse: false,
            }),
            cx,
        );
        window.pointer_up(seam, MouseButton::Left, cx);
        window.render_frame(cx);
    });
    assert_eq!(layout_widths(cx, &app).0, conn_state::SIDEBAR_DEFAULT_WIDTH);
}

#[gpui_kit::test]
fn dragging_the_right_panel_seam_resizes_the_panel(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    let (_, before) = layout_widths(cx, &app);
    let seam = seam_x(cx, window, "Resize panel");
    let to = drag_seam(cx, window, seam, -80.0);
    release(cx, window, to);
    let (_, after) = layout_widths(cx, &app);
    assert!(
        (after - (before + 80.0)).abs() < 1.5,
        "dragging left widens the panel: {before} -> {after}"
    );
}

#[gpui_kit::test]
fn a_seam_drag_keeps_the_width_for_the_next_launch_and_a_reset_forgets_it(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    assert_eq!(
        cx.read(|cx| app.read(cx).saved_panel_widths_for_test()),
        (None, None)
    );
    let seam = seam_x(cx, window, "Resize sidebar");
    let to = drag_seam(cx, window, seam, 50.0);
    release(cx, window, to);
    let (sidebar, _) = layout_widths(cx, &app);
    assert_eq!(
        cx.read(|cx| app.read(cx).saved_panel_widths_for_test()),
        (Some(sidebar), None),
        "the width it ended on is kept"
    );
    // A press that goes nowhere keeps nothing new.
    render_twice(cx, window);
    let seam = seam_x(cx, window, "Resize sidebar");
    let to = drag_seam(cx, window, seam, 0.0);
    release(cx, window, to);
    assert_eq!(
        cx.read(|cx| app.read(cx).saved_panel_widths_for_test()).0,
        Some(sidebar)
    );
}

#[gpui_kit::test]
fn a_wide_sidebar_squeezes_the_right_panel_as_drawn_and_keeps_its_width(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    let (_, panel) = layout_widths(cx, &app);
    let seam = seam_x(cx, window, "Resize sidebar");
    let to = drag_seam(cx, window, seam, 400.0);
    release(cx, window, to);
    let (sidebar, panel_after) = layout_widths(cx, &app);
    assert_eq!(sidebar, conn_state::SIDEBAR_MAX_WIDTH);
    assert_eq!(
        panel_after, panel,
        "the width kept for the panel is not touched"
    );
    let drawn = |cx: &mut TestAppContext, viewport_w: f32| {
        cx.read(|cx| {
            app.read(cx)
                .right_panel_effective_width_for_test(viewport_w)
        })
    };
    // Beside a 480px sidebar the chat keeps 280 and the panel its 600: 1440 - 480 - 8 - 280 = 672.
    assert_eq!(drawn(cx, TEST_WINDOW_WIDTH), panel);
    // A narrower window (1300px) squeezes the panel to 1300 - 480 - 8 - 280 = 532, the gaps
    // being 4px each.
    assert_eq!(drawn(cx, 1300.0), 532.0);
}

/// The chat column as drawn in the last frame.
fn chat_width(cx: &mut TestAppContext, window: AnyWindowHandle) -> f32 {
    cx.update_window(window, |_, window, _| {
        f32::from(window.find("conn-chat-column").bounds().size.width)
    })
    .expect("mounted window")
}

/// Moves the held pointer to `to` and draws the frame.
fn hold_at(cx: &mut TestAppContext, window: AnyWindowHandle, to: Point<Pixels>) {
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(to, Some(MouseButton::Left), cx);
        window.render_frame(cx);
    });
}

#[gpui_kit::test]
fn the_right_panel_seam_stops_where_the_thread_is_280_and_comes_back_at_once(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_with_right_panel(cx);
    let seam = seam_x(cx, window, "Resize panel");
    // Far past the limit: the panel takes all but the thread's 280.
    let past = drag_seam(cx, window, seam, -2000.0);
    let limit = TEST_WINDOW_WIDTH - conn_state::SIDEBAR_DEFAULT_WIDTH - 8.0 - 280.0;
    assert_eq!(layout_widths(cx, &app).1, limit);
    assert_eq!(chat_width(cx, window), 280.0);
    // Pulling on past the stop changes nothing ...
    let further = Point {
        x: past.x - px(40.0),
        y: seam.y,
    };
    hold_at(cx, window, further);
    assert_eq!(layout_widths(cx, &app).1, limit);
    // ... and 10px back from there, far left of the seam, widens the thread at once.
    let back = Point {
        x: further.x + px(10.0),
        y: seam.y,
    };
    hold_at(cx, window, back);
    assert_eq!(layout_widths(cx, &app).1, limit - 10.0);
    assert_eq!(chat_width(cx, window), 290.0);
    release(cx, window, back);
    assert_eq!(
        cx.read(|cx| app.read(cx).saved_panel_widths_for_test()).1,
        Some(limit - 10.0),
        "the width it ended on is kept"
    );
}

#[gpui_kit::test]
fn a_drag_that_ends_where_it_began_keeps_no_width(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    let seam = seam_x(cx, window, "Resize panel");
    // Out past the stop and back to the start: the drag re-anchored at the stop, yet the width
    // it ended on is the one it began with.
    let past = drag_seam(cx, window, seam, -2000.0);
    let limit = TEST_WINDOW_WIDTH - conn_state::SIDEBAR_DEFAULT_WIDTH - 8.0 - 280.0;
    let back = Point {
        x: past.x + px(limit - 600.0),
        y: seam.y,
    };
    hold_at(cx, window, back);
    assert_eq!(layout_widths(cx, &app).1, 600.0);
    release(cx, window, back);
    assert_eq!(
        cx.read(|cx| app.read(cx).saved_panel_widths_for_test()).1,
        None
    );
}

#[gpui_kit::test]
fn a_closed_sidebar_leaves_the_right_panel_all_but_the_thread_minimum(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar(cx)));
    render_twice(cx, window);
    let seam = seam_x(cx, window, "Resize panel");
    let to = drag_seam(cx, window, seam, -2000.0);
    release(cx, window, to);
    // 70% of the window (1008) binds before 1440 - 4 - 280.
    assert_eq!(layout_widths(cx, &app).1, 1008.0);
    // The smallest window: the thread keeps 280 and the panel the rest, 760 - 4 - 280 = 476.
    let minimum = size(
        px(crate::MIN_WINDOW_WIDTH_PX),
        px(crate::MIN_WINDOW_HEIGHT_PX),
    );
    cx.simulate_window_resize(window, minimum);
    cx.run_until_parked();
    render_twice(cx, window);
    assert_eq!(chat_width(cx, window), 280.0);
    assert_eq!(
        cx.read(|cx| app
            .read(cx)
            .right_panel_effective_width_for_test(minimum.width.into())),
        476.0
    );
}

#[gpui_kit::test]
fn a_saved_panel_width_is_restored_and_drawn_up_to_the_thread_minimum(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    // A width saved beside a 280px thread is drawn as it was saved.
    let saved = TEST_WINDOW_WIDTH - conn_state::SIDEBAR_DEFAULT_WIDTH - 8.0 - 280.0;
    cx.update(|cx| app.update(cx, |app, cx| app.set_right_panel_width_for_test(saved, cx)));
    render_twice(cx, window);
    assert_eq!(layout_widths(cx, &app).1, saved);
    assert_eq!(chat_width(cx, window), 280.0);
    // A wider saved width is kept and drawn at the limit; the thread still has its 280.
    cx.update(|cx| app.update(cx, |app, cx| app.set_right_panel_width_for_test(1200.0, cx)));
    render_twice(cx, window);
    assert_eq!(layout_widths(cx, &app).1, 1200.0);
    assert_eq!(chat_width(cx, window), 280.0);
    // In a window too small for both minimums the sidebar is drawn at its 208, the panel keeps
    // its 360 and the thread has the rest.
    let minimum = size(
        px(crate::MIN_WINDOW_WIDTH_PX),
        px(crate::MIN_WINDOW_HEIGHT_PX),
    );
    cx.simulate_window_resize(window, minimum);
    cx.run_until_parked();
    render_twice(cx, window);
    assert_eq!(
        chat_width(cx, window),
        crate::MIN_WINDOW_WIDTH_PX
            - conn_state::SIDEBAR_MIN_WIDTH
            - 8.0
            - conn_state::RIGHT_PANEL_MIN_WIDTH
    );
}
