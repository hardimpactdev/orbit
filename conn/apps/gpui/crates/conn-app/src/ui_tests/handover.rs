//! A handover guest's right panel: no Chromium surface mounts until the old process exits; the
//! outgoing app's live Observer frame stands in for it, and nothing (no handed-over PNG) covers
//! the surface once it mounts.

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};

use super::{mount_two_thread_app, render_frames};
use crate::handover::{self, TestHandover};

fn shows(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> bool {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .elements()
            .iter()
            .any(|e| e.path().last().is_some_and(|last| last.to_string() == id))
    })
    .expect("render frame and inspect element tree")
}

#[gpui_kit::test]
fn a_guest_mounts_its_browser_only_once_chromium_is_released(cx: &mut TestAppContext) {
    let _browser_mode = crate::panels::set_test_declarative_browser_enabled(Some(false));
    guest_browser_waits_for_the_old_process(cx, false);
}

#[gpui_kit::test]
fn a_guest_mounts_its_declarative_browser_only_once_chromium_is_released(cx: &mut TestAppContext) {
    let _browser_mode = crate::panels::set_test_declarative_browser_enabled(Some(true));
    guest_browser_waits_for_the_old_process(cx, true);
}

fn guest_browser_waits_for_the_old_process(cx: &mut TestAppContext, declarative: bool) {
    let _state = TestHandover::incoming();
    let (window, app) = mount_two_thread_app(cx);
    let panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.open_browser_tab("https://guest.example/".into(), false, cx);
        });
    });
    render_frames(cx, window);
    let mounted = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let panel = panel.read(cx);
            if declarative {
                usize::from(panel.declarative_browser_for_test().is_some())
            } else {
                panel.browser_count_for_test()
            }
        })
    };
    assert_eq!(
        mounted(cx),
        0,
        "the old process still holds the browser profile"
    );
    assert!(
        !shows(cx, window, "right-panel-handover-observer"),
        "without an Observer frame the place stays empty"
    );

    handover::mark_taken_over();
    handover::mark_outgoing_gone();
    cx.update(|cx| panel.update(cx, |_, cx| cx.notify()));
    render_frames(cx, window);
    assert_eq!(mounted(cx), 1, "the surface mounts at once");
    assert!(
        !shows(cx, window, "right-panel-handover-observer"),
        "and nothing stands in for it any more"
    );
}

fn observer_frame(width: u32, height: u32) -> conn_web::FrameSnapshot {
    conn_web::FrameSnapshot {
        generation: 1,
        width,
        height,
        bgra: [40, 50, 60, 255].repeat((width * height) as usize),
    }
}

#[gpui_kit::test]
fn a_handover_guest_paints_its_live_observer_frame(cx: &mut TestAppContext) {
    let _browser_mode = crate::panels::set_test_declarative_browser_enabled(Some(false));
    let _state = TestHandover::incoming();
    let (window, app) = mount_two_thread_app(cx);
    let panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    // A ring at generation 1 with no pixels yet is not a frame: nothing to paint.
    assert!(
        crate::panels::observer_image(conn_web::FrameSnapshot {
            generation: 1,
            width: 0,
            height: 0,
            bgra: Vec::new(),
        })
        .is_none()
    );
    let image = crate::panels::observer_image(observer_frame(2, 2)).expect("rendered frame");
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.set_observer_frame(11, image, cx);
        });
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.open_browser_tab("https://observed.example/".into(), false, cx);
        });
    });
    render_frames(cx, window);
    assert!(cx.read(|cx| panel.read(cx).observer_painted()));
    assert!(
        shows(cx, window, "right-panel-handover-observer"),
        "the observed page paints live in the surface's place"
    );
    assert_eq!(
        cx.read(|cx| panel.read(cx).browser_count_for_test()),
        0,
        "no Chromium surface of its own mounts while the old process runs"
    );

    // No rendered frame in time: the place stays empty until this copy mounts its own page.
    cx.update(|cx| panel.update(cx, |panel, cx| panel.clear_observer_frame(cx)));
    render_frames(cx, window);
    assert!(!cx.read(|cx| panel.read(cx).observer_painted()));
    assert!(!shows(cx, window, "right-panel-handover-observer"));
}

/// Polls (the preview host works on the app's Tokio runtime) until `condition` holds.
fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let began = std::time::Instant::now();
    while !condition() {
        assert!(
            began.elapsed() < std::time::Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// An app linked to `server`, with one Browser tab on `thread-selected` registered there.
fn hosting_app(
    cx: &mut TestAppContext,
    server: &std::sync::Arc<crate::preview_host::tests::FakeServer>,
) -> (
    AnyWindowHandle,
    gpui_kit::Entity<crate::app::ConnMacApp>,
    impl Fn(bool) -> crate::preview_host::EnvConnection + use<>,
    conn_state::BrowserTabId,
) {
    let (window, app) = mount_two_thread_app(cx);
    let environment = cx.update(|cx| {
        app.read(cx)
            .panel_owner_for_test("thread-selected")
            .environment
    });
    let api = server.clone();
    let link = move |connected: bool| crate::preview_host::EnvConnection {
        environment: environment.clone(),
        api: api.clone(),
        connection: None,
        connected,
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.set_preview_envs_for_test(vec![link(true)], cx);
            app.open_browser_tab("https://hosted.example/".into(), false, cx);
        })
    });
    render_frames(cx, window);
    let tab = cx.update(|cx| match &app.read(cx).right_panel_tabs().tabs()[0] {
        conn_state::PanelSurface::Browser(id) => *id,
        other => panic!("{other:?} is not a browser tab"),
    });
    (window, app, link, tab)
}

/// The outgoing app detaches its preview tabs at GO without closing a record; no sync hosts
/// them again until the handover is called off, which hosts each under the record it had.
#[gpui_kit::test]
fn an_outgoing_app_detaches_its_preview_tabs_until_the_handover_is_called_off(
    cx: &mut TestAppContext,
) {
    let _state = TestHandover::outgoing();
    let server = std::sync::Arc::new(crate::preview_host::tests::FakeServer::default());
    let (window, app, link, tab) = hosting_app(cx, &server);
    wait_for("the registration", || {
        server.registrations().len() == 1 && server.live_streams() == 1
    });
    let record = server.registrations()[0].1.clone();

    let moved = cx.update(|cx| app.update(cx, |app, _| app.detach_preview_for_handover()));
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].browser_tab_id, tab);
    assert_eq!(
        moved[0].server_tab_id, record,
        "GO carries the exact record"
    );
    assert_eq!(moved[0].owner.thread, "thread-selected");
    wait_for("the stream to end", || server.live_streams() == 0);
    assert!(server.closed().is_empty(), "no record closed");

    // Ordinary syncs before DONE host nothing again.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-other", cx);
            app.select_thread("thread-selected", cx);
            app.set_preview_envs_for_test(vec![link(true)], cx);
        })
    });
    render_frames(cx, window);
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert_eq!(server.registrations().len(), 1, "nothing registers again");
    assert!(cx.update(|cx| app.read(cx).preview_hosted_for_test().is_empty()));

    // Called off: the tab registers again under its record; none opens.
    cx.update(|cx| app.update(cx, |app, cx| app.fail_handover(cx)));
    wait_for("the registration again", || {
        server.registrations().len() == 2 && server.live_streams() == 1
    });
    assert_eq!(server.registrations()[1].1, record);
    assert_eq!(server.opened(), 1, "no fresh record");
    assert!(server.closed().is_empty());
    quit_detached(cx, &app);
}

/// An explicit quit closes the tabs' records; a detaching quit only lets go of them, and an
/// outgoing app whose tabs went to the new copy leaves them alone even on an explicit quit.
#[gpui_kit::test]
fn quitting_closes_preview_records_only_on_an_explicit_quit(cx: &mut TestAppContext) {
    use crate::app::PreviewQuit;
    use crate::runtime_warmup::HostQuitMode;
    let _state = TestHandover::outgoing();
    let server = std::sync::Arc::new(crate::preview_host::tests::FakeServer::default());
    let (_window, app, _link, _tab) = hosting_app(cx, &server);
    wait_for("the registration", || server.live_streams() == 1);
    let quit = |cx: &mut TestAppContext, mode| {
        cx.update(|cx| app.update(cx, |app, _| app.leave_preview_tabs_on_quit(mode)))
    };
    assert_eq!(quit(cx, HostQuitMode::Detach), PreviewQuit::Detached);
    wait_for("the stream to end", || server.live_streams() == 0);
    assert!(
        server.closed().is_empty(),
        "a detaching quit closes nothing"
    );
    assert_eq!(quit(cx, HostQuitMode::Shutdown), PreviewQuit::HandedOver);
    assert!(
        server.closed().is_empty(),
        "handed-over tabs stay the new copy's"
    );

    let other = std::sync::Arc::new(crate::preview_host::tests::FakeServer::default());
    let (_window, app, _link, _tab) = hosting_app(cx, &other);
    wait_for("the registration", || other.live_streams() == 1);
    let record = other.registrations()[0].1.clone();
    assert_eq!(
        cx.update(|cx| app.update(cx, |app, _| app
            .leave_preview_tabs_on_quit(HostQuitMode::Shutdown))),
        PreviewQuit::Closed
    );
    assert_eq!(other.closed(), [record], "Cmd+Q closes the record");
}

/// The new copy registers each tab GO handed over under exactly its record, still listed as the
/// old app's, and never adopts another orphan for it or opens one.
#[gpui_kit::test]
fn a_new_copy_hosts_each_handed_over_tab_under_its_exact_record(cx: &mut TestAppContext) {
    let _state = TestHandover::incoming();
    let server = std::sync::Arc::new(crate::preview_host::tests::FakeServer::default());
    server.list_record("thread-selected", "orphan", None);
    server.list_record("thread-selected", "moved-record", Some("Test Mac"));
    let (window, app, _link, tab) = hosting_app(cx, &server);
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(
        server.registrations().is_empty(),
        "a guest hosts nothing while the old process runs"
    );
    let owner = cx.update(|cx| app.read(cx).panel_owner_for_test("thread-selected"));
    let go = handover::Go {
        preview_tabs: vec![crate::preview_host::HandoverPreviewTab {
            environment_id: owner.environment.clone(),
            owner,
            browser_tab_id: tab,
            server_tab_id: "moved-record".to_owned(),
        }],
        ..handover::Go::default()
    };
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.take_over_and_start_exclusive_for_test(&go, window, cx)
        })
    })
    .expect("window");
    render_frames(cx, window);
    wait_for("the registration", || server.live_streams() == 1);
    assert_eq!(
        cx.update(|cx| app.read(cx).preview_hosted_for_test()),
        [(tab, Some("moved-record".to_owned()))]
    );
    assert_eq!(server.registrations()[0].1, "moved-record");
    assert_eq!(server.opened(), 0, "no fresh record");
    quit_detached(cx, &app);
}

/// Lets every host go before the test ends, so none ends on the client's runtime after it.
fn quit_detached(cx: &mut TestAppContext, app: &gpui_kit::Entity<crate::app::ConnMacApp>) {
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.leave_preview_tabs_on_quit(crate::runtime_warmup::HostQuitMode::Detach)
        })
    });
}
