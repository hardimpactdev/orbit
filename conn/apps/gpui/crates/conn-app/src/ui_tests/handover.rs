//! A handover guest's right panel: no Chromium surface mounts until the old process exits, and
//! the handed-over frame stands in for it until the live page draws.

use std::sync::Arc;

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, RenderImage, TestAppContext};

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

fn mask() -> Arc<RenderImage> {
    let bgra = [10, 20, 30, 255].repeat(4);
    let png = handover::encode_mask(2, 2, &bgra).expect("encode");
    handover::mask_image(&png).expect("decode")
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
        panel.update(cx, |panel, cx| panel.set_handover_mask(mask(), cx));
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.open_browser_tab("https://mask.example/".into(), false, cx);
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
        shows(cx, window, "right-panel-handover-mask"),
        "the handed-over frame stands in for the page"
    );

    handover::mark_taken_over();
    handover::mark_outgoing_gone();
    cx.update(|cx| panel.update(cx, |_, cx| cx.notify()));
    render_frames(cx, window);
    assert_eq!(mounted(cx), 1);
    assert!(
        shows(cx, window, "right-panel-handover-mask"),
        "the frame covers the page until it draws"
    );
    let held = cx.update(|cx| panel.update(cx, |panel, cx| panel.settle_handover_mask(false, cx)));
    assert!(held, "the page has not drawn yet");
    let held = cx.update(|cx| panel.update(cx, |panel, cx| panel.settle_handover_mask(true, cx)));
    assert!(!held, "the mask timeout lets it go");
    assert!(!cx.read(|cx| panel.read(cx).handover_mask_held()));
    assert!(!shows(cx, window, "right-panel-handover-mask"));
}

#[gpui_kit::test]
fn the_mask_goes_once_another_tab_shows(cx: &mut TestAppContext) {
    let _browser_mode = crate::panels::set_test_declarative_browser_enabled(Some(false));
    let _state = TestHandover::incoming();
    let (window, app) = mount_two_thread_app(cx);
    let panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    cx.update(|cx| {
        panel.update(cx, |panel, cx| panel.set_handover_mask(mask(), cx));
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.open_browser_tab("https://mask.example/".into(), false, cx);
        });
    });
    render_frames(cx, window);
    handover::mark_taken_over();
    handover::mark_outgoing_gone();
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.set_tab(conn_state::RightPanelTab::Files, cx)
        });
    });
    render_frames(cx, window);
    let held = cx.update(|cx| panel.update(cx, |panel, cx| panel.settle_handover_mask(false, cx)));
    assert!(!held, "the Files tab has no page to wait for");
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
fn a_handover_guest_paints_its_observer_frame_before_the_png(cx: &mut TestAppContext) {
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
            panel.set_handover_mask(mask(), cx);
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
    assert!(!shows(cx, window, "right-panel-handover-mask"));
    assert_eq!(
        cx.read(|cx| panel.read(cx).browser_count_for_test()),
        0,
        "no Chromium surface of its own mounts while the old process runs"
    );

    // No rendered frame in time: the PNG stands in again.
    cx.update(|cx| panel.update(cx, |panel, cx| panel.clear_observer_frame(cx)));
    render_frames(cx, window);
    assert!(!cx.read(|cx| panel.read(cx).observer_painted()));
    assert!(!shows(cx, window, "right-panel-handover-observer"));
    assert!(shows(cx, window, "right-panel-handover-mask"));
}
