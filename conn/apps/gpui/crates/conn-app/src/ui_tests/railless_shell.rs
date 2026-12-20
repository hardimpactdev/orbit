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

    // 4. Minimum sidebar width (`208px`) leaves Hide sidebar + Settings cleanly separated.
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
    assert_eq!(conn_state::SIDEBAR_MIN_WIDTH, 208.0);
    let min_hide = bounds_of(cx, window, "sidebar-collapse-btn");
    let min_settings = bounds_of(cx, window, "sidebar-settings-btn");
    assert!(
        min_settings.left() - min_hide.right() >= gpui_kit::px(20.0),
        "minimum sidebar must keep clear separation between Hide sidebar and Settings"
    );

    // 5. With an update waiting, the minimum width still fits Hide sidebar, the update button and
    // Settings at their full `28px`, in order, with the update button `4px` left of Settings.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_available_update_for_test(
                Some(crate::update_check::AvailableUpdate {
                    install_path: std::path::PathBuf::from("/Applications/Commander.app"),
                    new_commit: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
                    new_short_version: Some("0.2.1".to_owned()),
                    new_bundle_version: Some("43".to_owned()),
                }),
                cx,
            );
        });
    });
    render_twice(cx, window);
    let hide = bounds_of(cx, window, "sidebar-collapse-btn");
    let update = bounds_of(cx, window, "sidebar-update-btn");
    let settings = bounds_of(cx, window, "sidebar-settings-btn");
    let near = |a: Pixels, b: f32| (f32::from(a) - b).abs() <= 0.5;
    for (name, b) in [
        ("Hide sidebar", hide),
        ("update", update),
        ("Settings", settings),
    ] {
        assert!(
            near(b.size.width, 28.0) && near(b.size.height, 28.0),
            "{name} keeps its full 28px hit target at the minimum sidebar width (got {:?})",
            b.size
        );
    }
    assert!(
        near(hide.left(), 90.0),
        "Hide sidebar stays locked at x = 90px (got {})",
        f32::from(hide.left())
    );
    assert!(
        update.left() - hide.right() >= gpui_kit::px(20.0),
        "the update button stays clear of Hide sidebar: {hide:?} / {update:?}"
    );
    assert!(
        near(settings.left() - update.right(), 4.0),
        "the update button sits 4px left of Settings: {update:?} / {settings:?}"
    );
}
