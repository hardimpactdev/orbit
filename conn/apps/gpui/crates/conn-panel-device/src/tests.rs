//! Headless renders of the Device panel's loading and failure states.

use conn_contract::DeviceServiceState;
use conn_theme::Tokens;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds,
    WindowOptions, px, size,
};
use serde_json::json;

use super::DevicePanel;
use conn_ui::theme::apply_kit_theme;

const HUB_DETAIL: &str = "Device support failed during waiting for the device hub to answer.";

/// The state `device.list` answers with when the local device hub never answered.
fn state(status: &str, revision: i64) -> DeviceServiceState {
    let detail = (status == "failed").then_some(HUB_DETAIL);
    serde_json::from_value(json!({
        "supportsHostRetry": true,
        "supportsToolUpdate": true,
        "supportsToolInspection": true,
        "hosts": [{
            "id": "local",
            "label": "This Mac",
            "platforms": [
                { "platform": "ios", "available": true },
                { "platform": "android", "available": false, "reason": "Android SDK not found." },
            ],
            "hubInstalled": true,
            "agentDeviceInstalled": true,
            "kind": "local",
        }],
        "hostStatus": status,
        "hostStatusDetail": detail,
        "hostStatuses": { "local": { "status": status, "detail": detail } },
        "devices": [],
        "sessions": [],
        "onboardingCompleted": true,
        "agentAccessEnabled": true,
        "hubBasePath": "/api/device-hub",
        "revision": revision,
        "easHosts": [],
        "simlockHosts": [],
    }))
    .expect("device state decodes")
}

fn mount(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<DevicePanel>) {
    mount_wide(cx, 900.0)
}

/// The panel alone in a window `width` points wide.
fn mount_wide(cx: &mut TestAppContext, width: f32) -> (AnyWindowHandle, Entity<DevicePanel>) {
    let (window, panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        let theme = conn_theme::theme_by_id("dark-ocean").expect("built-in theme");
        let tokens = Tokens::derive(&theme);
        apply_kit_theme(&tokens, cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Point::default(),
                size(px(width), px(900.0)),
            ))),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            window.activate_window();
            cx.new(|cx| DevicePanel::new(tokens, None, window, cx))
        })
        .expect("window opens")
    });
    (window, panel)
}

fn labels(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .elements()
            .iter()
            .filter_map(|e| e.label().map(str::to_owned))
            .collect()
    })
    .expect("window")
}

fn apply(cx: &mut TestAppContext, panel: &Entity<DevicePanel>, next: DeviceServiceState) {
    cx.update(|cx| panel.update(cx, |panel, cx| panel.apply_device_state(next, cx)));
}

#[gpui_kit::test]
fn a_failed_local_host_leaves_finding_devices_for_its_error_and_retry(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);

    // The hub is starting: the loading view.
    apply(cx, &panel, state("starting", 1));
    let starting = labels(cx, window);
    assert!(!starting.iter().any(|l| l == HUB_DETAIL), "{starting:?}");
    assert!(!starting.iter().any(|l| l == "Retry"), "{starting:?}");
    assert!(cx.update(|cx| panel.read(cx).loading_for_test()));

    // `device.list` answers with the failure: the error and one Retry replace the progress.
    apply(cx, &panel, state("failed", 3));
    let failed = labels(cx, window);
    assert!(!cx.update(|cx| panel.read(cx).loading_for_test()));
    assert_eq!(
        failed.iter().filter(|l| *l == HUB_DETAIL).count(),
        1,
        "{failed:?}"
    );
    assert_eq!(
        failed.iter().filter(|l| *l == "Retry").count(),
        1,
        "{failed:?}"
    );

    // A late, older "starting" state from the other channel does not bring the progress back.
    apply(cx, &panel, state("starting", 2));
    assert!(!cx.update(|cx| panel.read(cx).loading_for_test()));
    assert!(labels(cx, window).iter().any(|l| l == HUB_DETAIL));
}

#[gpui_kit::test]
fn a_failed_device_list_while_starting_shows_the_error_and_retry(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    apply(cx, &panel, state("starting", 1));
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.list_pending = false;
            panel.record_list_error("The device list did not answer within 120 seconds.".into());
            cx.notify();
        });
    });
    let shown = labels(cx, window);
    assert!(cx.update(|cx| panel.read(cx).loading_for_test()));
    assert!(
        shown
            .iter()
            .any(|l| l == "The device list did not answer within 120 seconds."),
        "{shown:?}"
    );
    assert!(shown.iter().any(|l| l == "Retry"), "{shown:?}");
}

/// A Mac VM candidate on a connection that never answers: enough to render and to start (and
/// stop) a session that keeps retrying.
fn vm_candidate(rt: &tokio::runtime::Runtime) -> super::ScreenCandidate {
    let (connection, _events) = conn_client::Connection::start(
        conn_client::ServerConfig {
            http_base_url: url::Url::parse("http://127.0.0.1:9/").expect("url"),
            credential: conn_client::Credential::Bearer("test-token".to_owned()),
        },
        rt.handle(),
    );
    super::ScreenCandidate {
        key: "env-mac-vm-1".to_owned(),
        label: "mac-vm-1".to_owned(),
        host: Some("studio".to_owned()),
        server_environment_id: Some("env-mac-vm-1".to_owned()),
        connection,
        current: false,
    }
}

#[gpui_kit::test]
fn lists_mac_vms_and_opens_one_without_device_chrome(cx: &mut TestAppContext) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let (window, panel) = mount(cx);
    apply(cx, &panel, state("ready", 1));
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));
    let candidate = vm_candidate(&rt);
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.vm.entries = vec![super::vm_stream::VmEntry {
                candidate: candidate.clone(),
                status: conn_client::screen::ScreenStatusResponse {
                    available: true,
                    enabled: true,
                    socket_present: true,
                    protocol_version: Some(1),
                },
            }];
            cx.notify();
        });
    });
    let listed = labels(cx, window);
    assert!(
        listed.iter().any(|l| l == "Virtual Machines"),
        "the section shows: {listed:?}"
    );
    assert!(
        listed.iter().any(|l| l == "Open mac-vm-1 screen"),
        "the VM row is a button: {listed:?}"
    );

    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |p, cx| p.vm_open(candidate, window, cx));
    })
    .expect("window");
    let open = labels(cx, window);
    for expected in [
        "Capture shortcuts",
        "1x 1440×900",
        "⌘Tab",
        "⌘Space",
        "Paste",
        "Copy",
        "Refresh",
        "Disconnect",
    ] {
        assert!(
            open.iter().any(|l| l == expected),
            "toolbar has {expected}: {open:?}"
        );
    }
    assert!(
        open.iter().any(|l| l.starts_with("Connecting")),
        "the status starts at Connecting: {open:?}"
    );
    assert!(
        !open.iter().any(|l| l == "Open mac-vm-1 screen"),
        "the list gives way to the screen: {open:?}"
    );
    assert!(
        cx.update(|cx| panel.read(cx).vm.stream.is_some()),
        "a visible selected VM streams"
    );

    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(false, cx)));
    assert!(
        cx.update(|cx| panel.read(cx).vm.stream.is_none()),
        "hiding the panel stops the stream"
    );
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    assert!(
        cx.update(|cx| panel.read(cx).vm.selected.is_none()),
        "Disconnect returns to the list"
    );
    rt.shutdown_background();
}

/// Opens `candidate`'s screen on a visible panel and gives it a stream configuration, as a
/// connected session has.
fn open_vm(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
    candidate: super::ScreenCandidate,
) {
    apply(cx, panel, state("ready", 1));
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |p, cx| {
            p.vm_open(candidate, window, cx);
            p.vm.config = Some(super::vm_stream::VmConfig {
                epoch: 1,
                logical_width: 1440,
                logical_height: 900,
                encoded_width: 1440,
                encoded_height: 900,
            });
        });
    })
    .expect("window");
}

#[gpui_kit::test]
fn the_vm_toolbar_wraps_inside_a_narrow_panel(cx: &mut TestAppContext) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let width = 420.0;
    let (window, panel) = mount_wide(cx, width);
    open_vm(cx, window, &panel, vm_candidate(&rt));
    // 2x has the widest resolution label.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.vm.retina = true;
            cx.notify();
        });
    });
    let toolbar = [
        "2x Retina 2880×1800",
        "Capture shortcuts",
        "⌘Tab",
        "⌘Space",
        "Paste",
        "Copy",
        "Refresh",
        "Disconnect",
    ];
    let placed: Vec<(String, f32)> = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window
                .elements()
                .iter()
                .filter_map(|e| {
                    let label = e.label()?;
                    toolbar
                        .contains(&label)
                        .then(|| (label.to_owned(), f32::from(e.bounds().right())))
                })
                .collect()
        })
        .expect("window");
    assert_eq!(
        placed.len(),
        toolbar.len(),
        "every control renders: {placed:?}"
    );
    for (label, right) in &placed {
        assert!(
            *right <= width,
            "{label} ends at {right}, past the {width}pt panel: {placed:?}"
        );
    }
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    rt.shutdown_background();
}

#[gpui_kit::test]
fn typed_text_waits_for_macos_to_compose_it(cx: &mut TestAppContext) {
    use gpui_kit::{EntityInputHandler as _, Keystroke};
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let (window, panel) = mount(cx);
    open_vm(cx, window, &panel, vm_candidate(&rt));
    let typed = |source: &'static str, ch: &str| {
        let mut k = Keystroke::parse(source).expect("keystroke");
        k.key_char = Some(ch.to_owned());
        k
    };
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |p, cx| {
            // Option+E on a US layout: the keystroke's key_char is the accent plus a no-break
            // space, which must not reach the VM.
            assert!(
                !p.vm_key_down(&typed("alt-e", "´\u{a0}"), cx),
                "a dead key is left for macOS to compose"
            );
            assert!(
                !p.vm_key_down(&typed("a", "a"), cx),
                "printable keys come back as composed text"
            );
            assert!(
                p.vm_key_down(&Keystroke::parse("enter").expect("keystroke"), cx),
                "named keys still go straight to the VM"
            );

            p.replace_and_mark_text_in_range(None, "´", None, window, cx);
            assert_eq!(
                p.marked_text_range(window, cx),
                Some(0..1),
                "the accent waits while macOS composes"
            );
            p.replace_text_in_range(None, "é", window, cx);
            assert_eq!(
                p.marked_text_range(window, cx),
                None,
                "the composed é is sent and the accent dropped"
            );
            assert!(
                p.accepts_text_input(window, cx),
                "an open, configured VM takes text"
            );
        });
    })
    .expect("window");
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    rt.shutdown_background();
}

/// Selects `candidate` on a hidden panel: the VM state of an open screen, with no session or
/// probe running, so no tokio thread wakes a GPUI task during the test.
fn select_vm(
    cx: &mut TestAppContext,
    panel: &Entity<DevicePanel>,
    candidate: super::ScreenCandidate,
) {
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_visible(false, cx);
            p.vm.selected = Some(candidate);
            p.vm.config = Some(super::vm_stream::VmConfig {
                epoch: 1,
                logical_width: 1440,
                logical_height: 900,
                encoded_width: 1440,
                encoded_height: 900,
            });
        })
    });
}

#[gpui_kit::test]
fn only_a_pending_copy_reaches_the_host_clipboard(cx: &mut TestAppContext) {
    use super::vm_stream::{VmEvent, VmStatus};
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let (_window, panel) = mount(cx);
    select_vm(cx, &panel, vm_candidate(&rt));
    let clipboard = |cx: &mut TestAppContext| {
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
    };
    let deliver = |cx: &mut TestAppContext, text: &str| {
        let event = VmEvent::Clipboard(text.to_owned());
        cx.update(|cx| panel.update(cx, |p, cx| p.vm_apply_event(event, cx)));
    };
    deliver(cx, "unsolicited");
    assert_eq!(clipboard(cx), None, "a reply nobody asked for is dropped");

    cx.update(|cx| panel.update(cx, |p, _| p.vm.copy_pending = Some(1)));
    deliver(cx, "asked");
    assert_eq!(
        clipboard(cx).as_deref(),
        Some("asked"),
        "the pending Copy lands"
    );
    deliver(cx, "again");
    assert_eq!(
        clipboard(cx).as_deref(),
        Some("asked"),
        "one Copy, one reply"
    );

    // A disconnect forgets the pending Copy, and so does closing the screen.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.vm.copy_pending = Some(2);
            p.vm_apply_event(VmEvent::Status(VmStatus::Connecting(None)), cx);
        })
    });
    deliver(cx, "late");
    assert_eq!(
        clipboard(cx).as_deref(),
        Some("asked"),
        "after a disconnect"
    );
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.vm.copy_pending = Some(3);
            p.vm_close(cx);
            assert_eq!(p.vm.copy_pending, None, "closing forgets it");
        })
    });
    rt.shutdown_background();
}

#[gpui_kit::test]
fn the_open_vm_closes_when_its_target_leaves_or_changes(cx: &mut TestAppContext) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let (_window, panel) = mount(cx);
    let candidate = vm_candidate(&rt);
    let selected = |cx: &mut TestAppContext| cx.update(|cx| panel.read(cx).vm.selected.is_some());
    let hand = |cx: &mut TestAppContext, list: Vec<super::ScreenCandidate>| {
        cx.update(|cx| panel.update(cx, |p, cx| p.set_screen_candidates(list, cx)));
    };
    select_vm(cx, &panel, candidate.clone());
    hand(cx, vec![candidate.clone()]);
    assert!(selected(cx), "the same target stays open");

    // Same key, another connection (a re-pair, a replaced VM): stale.
    hand(cx, vec![vm_candidate(&rt)]);
    assert!(!selected(cx), "another connection closes it");

    select_vm(cx, &panel, candidate.clone());
    let mut other_env = candidate.clone();
    other_env.server_environment_id = Some("env-other".to_owned());
    hand(cx, vec![other_env]);
    assert!(!selected(cx), "another environment id closes it");

    select_vm(cx, &panel, candidate);
    hand(cx, Vec::new());
    assert!(!selected(cx), "a removed VM closes");
    rt.shutdown_background();
}
