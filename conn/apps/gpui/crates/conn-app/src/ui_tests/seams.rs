//! Panel seam tests: drag to resize and double-click to reset.

use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, MouseButton, Pixels, Point, TestAppContext, px, size,
};

use crate::app::ConnMacApp;
use crate::shell::header_presses;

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

/// Two presses at `at`, the second of a double click. The test pointer always reports one click.
fn double_click(cx: &mut TestAppContext, window: AnyWindowHandle, at: Point<Pixels>) {
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(at, None, cx);
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
        window.dispatch_event(
            gpui_kit::InputEvent::to_platform_input(gpui_kit::MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: window.modifiers(),
                click_count: 2,
                first_mouse: false,
            }),
            cx,
        );
        window.pointer_up(at, MouseButton::Left, cx);
        window.render_frame(cx);
    });
}

#[gpui_kit::test]
fn a_width_survives_closing_and_a_double_click_clears_it(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    let saved = |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).saved_panel_widths_for_test());
    for (label, dx) in [("Resize sidebar", 80.0), ("Resize panel", -80.0)] {
        let seam = seam_x(cx, window, label);
        let to = drag_seam(cx, window, seam, dx);
        release(cx, window, to);
        render_twice(cx, window);
    }
    let dragged = layout_widths(cx, &app);
    assert_eq!(
        dragged,
        (
            conn_state::SIDEBAR_DEFAULT_WIDTH + 80.0,
            conn_state::RIGHT_PANEL_DEFAULT_WIDTH + 80.0
        )
    );
    assert_eq!(saved(cx), (Some(dragged.0), Some(dragged.1)));
    for _ in 0..2 {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.toggle_sidebar(cx);
                app.toggle_right_panel(cx);
            })
        });
        render_twice(cx, window);
    }
    assert_eq!(layout_widths(cx, &app), dragged, "reopened as they were");

    let seam = seam_x(cx, window, "Resize sidebar");
    double_click(cx, window, seam);
    assert_eq!(
        layout_widths(cx, &app),
        (conn_state::SIDEBAR_DEFAULT_WIDTH, dragged.1)
    );
    assert_eq!(saved(cx), (None, Some(dragged.1)));
    render_twice(cx, window);
    let seam = seam_x(cx, window, "Resize panel");
    double_click(cx, window, seam);
    assert_eq!(
        layout_widths(cx, &app).1,
        conn_state::RIGHT_PANEL_DEFAULT_WIDTH
    );
    assert_eq!(saved(cx), (None, None));
}

#[gpui_kit::test]
fn the_header_moves_and_zooms_the_window_through_a_divider(cx: &mut TestAppContext) {
    let (window, app) = mount_with_right_panel(cx);
    let widths = layout_widths(cx, &app);
    for label in ["Resize sidebar", "Resize panel"] {
        let seam = seam_x(cx, window, label);
        header_presses();
        // On the divider, and on the bare gap above and under it.
        for y in [2.0, 22.0, 42.0] {
            let at = Point {
                x: seam.x,
                y: px(y),
            };
            let to = drag_seam(cx, window, at, 40.0);
            release(cx, window, to);
            assert_eq!(
                header_presses(),
                [false],
                "{label} at {y}: moves the window"
            );
        }
        let divider = Point {
            x: seam.x,
            y: px(22.0),
        };
        double_click(cx, window, divider);
        assert_eq!(header_presses(), [false, true], "{label}: zooms the window");
        assert_eq!(layout_widths(cx, &app), widths, "and resizes nothing");
        // Under the header the gap resizes.
        let to = drag_seam(
            cx,
            window,
            Point {
                x: seam.x,
                y: px(46.0),
            },
            0.0,
        );
        release(cx, window, to);
        assert!(header_presses().is_empty(), "{label}");
    }
}

/// The minimap starts where the thread list's handle ends: both take their own presses, also
/// after the list was dragged to a limit and back.
#[gpui_kit::test]
fn each_edge_comes_back_from_its_limits_beside_the_minimap(cx: &mut TestAppContext) {
    let (window, app) = super::narrow_thread::mount_thread(cx);
    let max = conn_state::sidebar_max_width(TEST_WINDOW_WIDTH, crate::shell::PANEL_GAP_PX);
    // Past each limit, then 30px back: from the card's side of the handle, next to the minimap.
    for (past, back, expected) in [
        (-2000.0, 30.0, conn_state::SIDEBAR_MIN_WIDTH + 30.0),
        (2000.0, -30.0, max - 30.0),
    ] {
        let (list, minimap) = cx
            .update_window(window, |_, window, _| {
                (
                    window.find_by_label("Resize sidebar").bounds(),
                    window.find("chat-toc-rail").bounds(),
                )
            })
            .expect("mounted window");
        assert!(
            minimap.left() >= list.right() - px(crate::shell::CARD_EDGE_PX),
            "{minimap:?} is beside {list:?}"
        );
        let from = Point {
            x: list.right() - px(1.0),
            y: minimap.center().y,
        };
        let to = drag_seam(cx, window, from, past);
        let back = Point {
            x: to.x + px(back),
            y: to.y,
        };
        hold_at(cx, window, back);
        assert_eq!(layout_widths(cx, &app).0, expected, "at once, from {past}");
        release(cx, window, back);
        assert_eq!(
            cx.read(|cx| app.read(cx).saved_panel_widths_for_test()).0,
            Some(expected)
        );
    }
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
    // In a window too small for both minimums the sidebar is drawn at its 208, the thread keeps
    // its 280 and the panel has the rest: 760 - 208 - 8 - 280 = 264.
    let resize = |cx: &mut TestAppContext, width: f32| {
        cx.simulate_window_resize(window, size(px(width), px(crate::MIN_WINDOW_HEIGHT_PX)));
        cx.run_until_parked();
        render_twice(cx, window);
    };
    let columns = |cx: &mut TestAppContext| {
        let chat = cx
            .update_window(window, |_, window, _| {
                window.find("conn-chat-column").bounds()
            })
            .expect("mounted window");
        let viewport = crate::MIN_WINDOW_WIDTH_PX;
        (
            f32::from(chat.left()) - 4.0,
            f32::from(chat.size.width),
            viewport - f32::from(chat.right()) - 4.0,
        )
    };
    resize(cx, crate::MIN_WINDOW_WIDTH_PX);
    assert_eq!(columns(cx), (208.0, 280.0, 264.0));
    // Neither edge moves there, by drag or by key, and the wider width stays kept.
    let kept = layout_widths(cx, &app);
    let saved = cx.read(|cx| app.read(cx).saved_panel_widths_for_test());
    for (right_panel, label) in ["Resize sidebar", "Resize panel"].into_iter().enumerate() {
        for dx in [-300.0, -40.0, 40.0, 300.0] {
            let seam = seam_x(cx, window, label);
            let to = drag_seam(cx, window, seam, dx);
            assert_eq!(columns(cx), (208.0, 280.0, 264.0), "{label} by {dx}");
            release(cx, window, to);
            assert_eq!(columns(cx), (208.0, 280.0, 264.0), "{label} by {dx}");
        }
        for key in ["left", "right"] {
            cx.update_window(window, |_, window, cx| {
                let focus = app.read(cx).seam_focus_for_test(right_panel == 1);
                window.focus(&focus, cx);
                window.press(key, cx);
                window.render_frame(cx);
            })
            .expect("mounted window");
            assert_eq!(columns(cx), (208.0, 280.0, 264.0), "{label} {key}");
        }
    }
    assert_eq!(layout_widths(cx, &app), kept);
    assert_eq!(
        cx.read(|cx| app.read(cx).saved_panel_widths_for_test()),
        saved
    );
    // One point narrower the thread has the window, and the other two lie over it.
    resize(cx, crate::MIN_WINDOW_WIDTH_PX - 1.0);
    assert_eq!(chat_width(cx, window), crate::MIN_WINDOW_WIDTH_PX - 1.0);
    // And a wide one draws the kept width again, up to the thread's 280.
    resize(cx, TEST_WINDOW_WIDTH);
    assert_eq!(layout_widths(cx, &app), kept);
    assert_eq!(chat_width(cx, window), 280.0);
}
