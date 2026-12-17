//! Railless shell geometry, header `Settings` placement, and sidebar toggle locking (`x = 90px`).

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Bounds, MouseButton, Pixels, TestAppContext};

use super::{click_row, has_label, kitchen_sink_shell, mount_app, render_twice};

fn bounds_of(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    id: &str,
) -> Bounds<Pixels> {
    cx.update_window(window, |_, w, _| {
        w.elements()
            .iter()
            .find(|e| e.path().last().is_some_and(|last| last.to_string() == id))
            .unwrap_or_else(|| panic!("no element with id `{id}`"))
            .bounds()
    })
    .unwrap_or_else(|e| panic!("window: {e}"))
}

#[gpui_kit::test]
fn railless_header_locks_sidebar_toggle_at_90px_and_places_settings_across_layouts(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
        });
    });
    render_twice(cx, window);

    // 1. Expanded sidebar: no workspace rail; Hide sidebar at x = 90px; Settings right-aligned.
    let _ = cx.update_window(window, |_, window, cx| {
        assert!(
            !has_label(window, cx, "Workspace rail"),
            "54px workspace rail must not render"
        );
    });
    let hide_btn = bounds_of(cx, window, "sidebar-collapse-btn");
    let settings_btn = bounds_of(cx, window, "sidebar-settings-btn");
    assert!(
        (f32::from(hide_btn.left()) - 90.0).abs() <= 0.5,
        "Hide sidebar must sit at x = 90px (got {})",
        f32::from(hide_btn.left())
    );
    assert!(
        (f32::from(hide_btn.size.width) - 28.0).abs() <= 0.5
            && (f32::from(hide_btn.size.height) - 28.0).abs() <= 0.5,
        "Hide sidebar must be 28x28"
    );
    let sidebar_width = cx.read(|cx| app.read(cx).layout().sidebar_width);
    assert!(
        (f32::from(settings_btn.right()) - (sidebar_width - 10.0)).abs() <= 1.0,
        "Settings must sit 10px from expanded sidebar right edge (right={}, sidebar_width={sidebar_width})",
        f32::from(settings_btn.right())
    );
    assert!(
        settings_btn.left() > hide_btn.right(),
        "Settings must not overlap Hide sidebar"
    );

    // Clicking expanded-header Settings opens the Settings modal, and Escape dismisses it.
    click_row(cx, window, "Open settings", MouseButton::Left);
    render_twice(cx, window);
    let _ = cx.update_window(window, |_, window, cx| {
        assert!(
            has_label(window, cx, "Settings"),
            "Expanded header Settings must open Settings modal"
        );
        window.press("escape", cx);
    });
    cx.run_until_parked();
    render_twice(cx, window);

    // 2. Collapsed sidebar (chat header): Show sidebar locked at x = 90px, Settings at x = 122px.
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar(cx)));
    render_twice(cx, window);
    let show_btn = bounds_of(cx, window, "header-open-sidebar");
    let collapsed_settings = bounds_of(cx, window, "header-open-settings");
    assert!(
        (f32::from(show_btn.left()) - 90.0).abs() <= 0.5,
        "Show sidebar must stay locked at x = 90px (got {})",
        f32::from(show_btn.left())
    );
    assert!(
        (f32::from(collapsed_settings.left()) - 122.0).abs() <= 0.5,
        "Collapsed header Settings must sit at x = 122px (90 + 28 + 4; got {})",
        f32::from(collapsed_settings.left())
    );
    click_row(cx, window, "Open settings", MouseButton::Left);
    render_twice(cx, window);
    let _ = cx.update_window(window, |_, window, cx| {
        assert!(
            has_label(window, cx, "Settings"),
            "Collapsed header Settings must open Settings modal"
        );
        window.press("escape", cx);
    });
    cx.run_until_parked();
    render_twice(cx, window);

    // 3. Collapsed sidebar + maximized right panel: Show sidebar at x = 90px, Settings at x = 122px.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.toggle_right_panel(cx);
            app.toggle_right_panel_maximized(cx);
        });
    });
    render_twice(cx, window);
    let panel_show = bounds_of(cx, window, "right-panel-open-sidebar");
    let panel_settings = bounds_of(cx, window, "right-panel-open-settings");
    assert!(
        (f32::from(panel_show.left()) - 90.0).abs() <= 0.5,
        "Maximized panel Show sidebar must sit at x = 90px (got {})",
        f32::from(panel_show.left())
    );
    assert!(
        (f32::from(panel_settings.left()) - 122.0).abs() <= 0.5,
        "Maximized panel Settings must sit at x = 122px (got {})",
        f32::from(panel_settings.left())
    );
    click_row(cx, window, "Open settings", MouseButton::Left);
    render_twice(cx, window);
    let _ = cx.update_window(window, |_, window, cx| {
        assert!(
            has_label(window, cx, "Settings"),
            "Maximized panel Settings must open Settings modal"
        );
        window.press("escape", cx);
    });
    cx.run_until_parked();
    render_twice(cx, window);

    // 4. Minimum sidebar width (`180px`) leaves Hide sidebar + Settings cleanly separated.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.toggle_right_panel_maximized(cx);
            app.toggle_sidebar(cx);
            app.set_sidebar_width_for_test(50.0, cx);
        });
    });
    render_twice(cx, window);
    assert_eq!(
        cx.read(|cx| app.read(cx).layout().sidebar_width),
        conn_state::SIDEBAR_MIN_WIDTH
    );
    assert_eq!(conn_state::SIDEBAR_MIN_WIDTH, 180.0);
    let min_hide = bounds_of(cx, window, "sidebar-collapse-btn");
    let min_settings = bounds_of(cx, window, "sidebar-settings-btn");
    assert!(
        min_settings.left() - min_hide.right() >= gpui_kit::px(20.0),
        "180px minimum sidebar must keep clear separation between Hide sidebar and Settings"
    );
}
