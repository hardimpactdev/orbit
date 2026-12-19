//! Header tests: the thread menu's copy submenu and the thread details card.

use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, MouseButton, TestAppContext};

use super::{center_by_label, has_label, kitchen_sink_shell, kitchen_sink_thread, mount_app};

#[gpui_kit::test]
fn thread_context_menu_copy_submenu_stays_open_on_hover_and_copies_path(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });

    // 1. Right-click a sidebar thread card to open the Thread Actions context menu.
    let row_pt = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Selected kitchen-sink thread")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate sidebar thread row: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(row_pt, None, cx);
        window.pointer_down(row_pt, MouseButton::Right, cx);
        window.pointer_up(row_pt, MouseButton::Right, cx);
        window.render_frame(cx);
    });
    assert!(
        cx.read(|cx| app.read(cx).thread_menu_open_for_test()),
        "right-clicking a sidebar thread row must open the Thread Actions menu"
    );

    // 2. Hover the `Copy` row to open the submenu.
    let copy_pt =
        match cx.update_window(window, |_, window, cx| center_by_label(window, cx, "Copy")) {
            Ok(pt) => pt,
            Err(err) => panic!("failed to locate Copy menu row: {err}"),
        };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(copy_pt, None, cx);
        window.render_frame(cx);
    });
    assert!(
        cx.read(|cx| app.read(cx).thread_menu_copy_open_for_test()),
        "hovering Copy must open the Copy submenu"
    );

    // 3. Move pointer onto `Path` inside the submenu — submenu MUST stay open!
    let path_pt =
        match cx.update_window(window, |_, window, cx| center_by_label(window, cx, "Path")) {
            Ok(pt) => pt,
            Err(err) => panic!("failed to locate Copy -> Path submenu row: {err}"),
        };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(path_pt, None, cx);
        window.render_frame(cx);
    });
    assert!(
        cx.read(|cx| app.read(cx).thread_menu_copy_open_for_test()),
        "hovering Path inside Copy submenu must keep the submenu open"
    );

    // 4. Click `Path` and assert the menu closes and copies the workspace path.
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_down(path_pt, MouseButton::Left, cx);
        window.pointer_up(path_pt, MouseButton::Left, cx);
        window.render_frame(cx);
    });
    assert!(
        !cx.read(|cx| app.read(cx).thread_menu_open_for_test()),
        "clicking Copy -> Path must dismiss the thread context menu"
    );
    let copied = cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(
        copied.as_deref(),
        Some("/tmp/conn-gpui-parity"),
        "Copy -> Path must copy the project workspace root to the clipboard"
    );
}

#[gpui_kit::test]
fn header_details_card_and_overlays_open_render_and_dismiss(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });

    // 1. Open and dismiss the Thread Details popover from the 44px header button.
    let details_btn = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Toggle thread details panel")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate header.thread-details: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(details_btn, None, cx);
        window.pointer_down(details_btn, MouseButton::Left, cx);
        window.pointer_up(details_btn, MouseButton::Left, cx);
        window.render_frame(cx);
        assert!(
            has_label(window, cx, "Thread details"),
            "clicking header.thread-details must render Thread details card"
        );
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            !has_label(window, cx, "Thread details"),
            "Escape must dismiss Thread details card"
        );
    });

    // 2. Open Cmd+K Command Palette, switch theme by typing + Enter, and verify dismissal.
    let _ = cx.update_window(window, |_, window, cx| {
        window.press("cmd-k", cx);
        window.render_frame(cx);
        assert!(
            has_label(window, cx, "Command palette"),
            "Cmd+K must open Command palette"
        );
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        window.input("T3 Code Light", cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        window.press("enter", cx);
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            !has_label(window, cx, "Command palette"),
            "Enter must execute palette action and dismiss Command palette"
        );
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).theme_id_for_test().to_owned()),
        "t3-code-light",
        "Cmd+K theme selection must switch active theme to t3-code-light"
    );

    // 3. Open Cmd+, Settings modal, render, and dismiss with Escape.
    let _ = cx.update_window(window, |_, window, cx| {
        window.press("cmd-,", cx);
        window.render_frame(cx);
        assert!(
            has_label(window, cx, "Settings"),
            "Cmd+, must open Settings modal"
        );
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        window.press("escape", cx);
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            !has_label(window, cx, "Settings"),
            "Escape must dismiss Settings modal"
        );
    });
}

#[gpui_kit::test]
fn thread_details_panel_persists_open_and_closed_state_across_thread_switches(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });

    // 1. Open Thread Details panel and its transient scripts sub-menu.
    let details_btn = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Toggle thread details panel")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate header.thread-details: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(details_btn, None, cx);
        window.pointer_down(details_btn, MouseButton::Left, cx);
        window.pointer_up(details_btn, MouseButton::Left, cx);
        window.render_frame(cx);
        assert!(
            has_label(window, cx, "Thread details"),
            "clicking header.thread-details must open Thread details panel"
        );
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.toggle_details_scripts_menu(cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
    });

    // 2. Switch to another thread by clicking its sidebar row: panel stays open, sub-menu closes.
    let pinned_row = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Pinned active thread")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate Pinned active thread row: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(pinned_row, None, cx);
        window.pointer_down(pinned_row, MouseButton::Left, cx);
        window.pointer_up(pinned_row, MouseButton::Left, cx);
        window.render_frame(cx);
        assert!(
            has_label(window, cx, "Thread details"),
            "Thread details panel must stay open when switching threads"
        );
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).selected_thread_for_test().map(str::to_owned)),
        Some("thread-pinned".to_owned()),
        "clicking sidebar row must switch active thread"
    );

    // 3. Close Thread Details panel, then switch back: panel stays closed.
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(details_btn, None, cx);
        window.pointer_down(details_btn, MouseButton::Left, cx);
        window.pointer_up(details_btn, MouseButton::Left, cx);
        window.render_frame(cx);
        assert!(
            !has_label(window, cx, "Thread details"),
            "clicking header.thread-details again must close Thread details panel"
        );
    });
    let selected_row = match cx.update_window(window, |_, window, cx| {
        center_by_label(window, cx, "Selected kitchen-sink thread")
    }) {
        Ok(pt) => pt,
        Err(err) => panic!("failed to locate Selected kitchen-sink thread row: {err}"),
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(selected_row, None, cx);
        window.pointer_down(selected_row, MouseButton::Left, cx);
        window.pointer_up(selected_row, MouseButton::Left, cx);
        window.render_frame(cx);
        assert!(
            !has_label(window, cx, "Thread details"),
            "Thread details panel must stay closed when switching threads"
        );
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).selected_thread_for_test().map(str::to_owned)),
        Some("thread-selected".to_owned()),
        "clicking sidebar row must switch back to thread-selected"
    );
}

/// What the header and the selected thread's sidebar row show, as faces.
fn header_and_row_faces(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<crate::app::ConnApp>,
    id: &str,
) -> (
    conn_desktop::orbit::ProjectIconFace,
    conn_desktop::orbit::ProjectIconFace,
) {
    cx.read(|cx| {
        let app = app.read(cx);
        let shell = app.shell();
        let row = shell.find_thread(id).expect("thread");
        let sidebar =
            crate::sidebar::ThreadProject::of(shell, row, shell.project(&row.project_id)).face();
        let record = conn_state::thread_details::ThreadRecord::resolve(shell, None, id);
        let (header, _) = crate::header::header_project(shell, record);
        (header.face(), sidebar)
    })
}

fn render(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle) {
    for _ in 0..2 {
        let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
        cx.run_until_parked();
    }
}

fn orbit_hq(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<crate::app::ConnApp>,
    name: &str,
    icon: serde_json::Value,
) -> serde_json::Value {
    let env = cx.read(|cx| app.read(cx).primary_environment_id_for_test());
    super::sidebar::project_sync_json(
        &env,
        &[(12, "orbit", name, icon)],
        &[("thread-selected", 12)],
    )
}

/// The header renders the Hub Project identity the sidebar row renders, icon and fallback alike,
/// while its click still opens a draft in the thread's own Conn project.
#[gpui_kit::test]
fn header_shows_the_hub_project_identity_the_sidebar_row_shows(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    render(cx, window);
    assert!(super::labelled(cx, window, "New thread in conn-gpui"));
    let (header, row) = header_and_row_faces(cx, &app, "thread-selected");
    assert_eq!(header, row, "no Hub snapshot: both show the Conn project");

    let hub = std::sync::Arc::new(crate::app::project_sync_tests::ScriptedHub::default());
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.install_project_sync_for_test(std::sync::Arc::clone(&hub));
        });
    });
    hub.push_json(&orbit_hq(
        cx,
        &app,
        "Orbit HQ",
        serde_json::json!({"kind": "emoji", "emoji": "🛰"}),
    ));
    cx.update(|cx| app.update(cx, |app, cx| app.run_project_sync_for_test(cx)));
    render(cx, window);
    assert!(super::labelled(cx, window, "New thread in Orbit HQ"));
    assert!(!super::labelled(cx, window, "New thread in conn-gpui"));
    let (header, row) = header_and_row_faces(cx, &app, "thread-selected");
    assert_eq!(
        header,
        conn_desktop::orbit::ProjectIconFace::Emoji("🛰".to_owned())
    );
    assert_eq!(header, row);

    // The Hub cleared the icon: both fall back to the shared monogram of its name.
    hub.push_json(&orbit_hq(cx, &app, "Orbit HQ", serde_json::Value::Null));
    cx.update(|cx| app.update(cx, |app, cx| app.run_project_sync_for_test(cx)));
    render(cx, window);
    let (header, row) = header_and_row_faces(cx, &app, "thread-selected");
    assert_eq!(
        header,
        conn_desktop::orbit::project_icon_face("Orbit HQ", "orbit", None)
    );
    assert_eq!(header, row);

    // Opening a draft from the header is independent of the identity shown.
    super::click_row(cx, window, "New thread in Orbit HQ", MouseButton::Left);
    assert_eq!(
        cx.read(|cx| app
            .read(cx)
            .open_draft_for_test()
            .map(|(_, project)| project)),
        Some("proj-parity".to_owned())
    );
}

/// A cold start shows the confirmed Hub and account's cached identity in the header and the
/// sidebar alike, a live read replaces it, and a refusal or another account clears it.
#[gpui_kit::test]
fn header_cold_start_shows_the_cached_identity_until_withdrawn(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("tempdir");
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let cache = || conn_desktop::orbit::ProjectIdentityCache::new(dir.path());
    // A previous run confirmed nick on the Hub and recorded Orbit HQ.
    let hub = std::sync::Arc::new(crate::app::project_sync_tests::ScriptedHub::default());
    hub.push_json(&orbit_hq(cx, &app, "Orbit HQ", serde_json::Value::Null));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.install_project_sync_with_cache_for_test(std::sync::Arc::clone(&hub), cache());
            app.confirm_account_for_test("https://gateway.orbit", "nick", cx);
            app.run_project_sync_for_test(cx);
        });
    });
    render(cx, window);
    assert!(super::labelled(cx, window, "New thread in Orbit HQ"));

    // The Hub refuses the profile fetch: the identity goes, from the header too.
    cx.update(|cx| app.update(cx, |app, cx| app.refuse_profile_fetch_for_test(cx)));
    render(cx, window);
    assert!(super::labelled(cx, window, "New thread in conn-gpui"));

    // A cold start: nothing cached shows before the Hub confirms the Hub and account.
    let hub = std::sync::Arc::new(crate::app::project_sync_tests::ScriptedHub::default());
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.install_project_sync_with_cache_for_test(std::sync::Arc::clone(&hub), cache());
        });
    });
    render(cx, window);
    assert!(super::labelled(cx, window, "New thread in conn-gpui"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.confirm_account_for_test("https://gateway.orbit", "nick", cx);
        });
    });
    render(cx, window);
    assert!(
        super::labelled(cx, window, "New thread in Orbit HQ"),
        "cached"
    );
    assert!(cx.read(|cx| {
        app.read(cx)
            .shell()
            .hub_filings()
            .is_some_and(conn_state::HubFilings::is_cached)
    }));
    let (header, row) = header_and_row_faces(cx, &app, "thread-selected");
    assert_eq!(header, row);

    // A transient failure keeps it; the live read replaces it.
    hub.push(Err(conn_desktop::orbit::GatewayError::Network(
        "down".to_owned(),
    )));
    cx.update(|cx| app.update(cx, |app, cx| app.run_project_sync_for_test(cx)));
    render(cx, window);
    assert!(super::labelled(cx, window, "New thread in Orbit HQ"));
    hub.push_json(&orbit_hq(cx, &app, "Orbit Hub", serde_json::Value::Null));
    cx.update(|cx| app.update(cx, |app, cx| app.run_project_sync_for_test(cx)));
    render(cx, window);
    assert!(
        super::labelled(cx, window, "New thread in Orbit Hub"),
        "live"
    );
    assert!(cx.read(|cx| {
        app.read(cx)
            .shell()
            .hub_filings()
            .is_some_and(|f| !f.is_cached())
    }));

    // Another account: its predecessor's identity goes at once.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.confirm_account_for_test("https://gateway.orbit", "beast", cx);
        });
    });
    render(cx, window);
    assert!(super::labelled(cx, window, "New thread in conn-gpui"));
}
