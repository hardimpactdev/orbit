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

/// A connection to a server that never answers, and its event receiver to keep alive.
fn dead_connection(
    rt: &tokio::runtime::Runtime,
) -> (
    conn_client::Connection,
    tokio::sync::mpsc::Receiver<conn_client::ClientEvent>,
) {
    conn_client::Connection::start(
        conn_client::ServerConfig {
            http_base_url: url::Url::parse("http://127.0.0.1:9/").expect("url"),
            credential: conn_client::Credential::Bearer("test-token".to_owned()),
        },
        rt.handle(),
    )
}

/// A runtime no other thread drives: its connections queue every call and stream until a test
/// runs it on its own thread, so nothing wakes the panel's tasks from another thread, which the
/// test scheduler rejects.
fn idle_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[gpui_kit::test]
fn a_new_connection_subscribes_again_and_leaves_finding_devices(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    let (a, _a_events) = dead_connection(&rt);
    let (b, _b_events) = dead_connection(&rt);

    // None -> A: the panel subscribes on A instead of keeping "Not connected to server.".
    let a_generation = cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_connection(Some(a.clone()), cx);
            assert!(p.connection.as_ref().is_some_and(|c| c.same_connection(&a)));
            assert!(p.list_pending, "device.list asks A");
            assert_eq!(p.state_error, None);
            assert!(p.loading_for_test());
            assert!(p.stream_id.is_some(), "subscribed on A");
            p.stream_generation
        })
    });

    // A answers, then A -> B: every A-scoped field starts over and B is asked afresh.
    apply(cx, &panel, state("ready", 7));
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.retrying_host_id = Some("local".to_owned());
            p.list_error = Some("old".to_owned());
            p.set_connection(Some(b.clone()), cx);
            assert!(p.connection.as_ref().is_some_and(|c| c.same_connection(&b)));
            assert!(p.stream_id.is_some(), "subscribed on B");
            assert_ne!(
                p.stream_generation, a_generation,
                "A's stream stops applying"
            );
            assert!(!p.loaded && !p.probed_once && p.applied_revision.is_none());
            assert!(p.list_pending, "device.list asks B");
            assert_eq!(p.list_error, None);
            assert_eq!(p.retrying_host_id, None);
            assert!(p.loading_for_test());
        });
    });

    // B answers: the loading view gives way to the picker, even with an older revision than A's.
    apply(cx, &panel, state("ready", 1));
    assert!(!cx.update(|cx| panel.read(cx).loading_for_test()));
    let shown = labels(cx, window);
    assert!(!shown.iter().any(|l| l == "Finding devices…"), "{shown:?}");
    rt.shutdown_background();
}

#[gpui_kit::test]
fn replies_from_a_connection_the_panel_left_change_nothing(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (_window, panel) = mount(cx);
    let (a, _a_events) = dead_connection(&rt);
    let (b, _b_events) = dead_connection(&rt);

    // On A: a host form is open mid-save, and `device.list` is in flight.
    let a_epoch = cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_connection(Some(a.clone()), cx);
            p.host_config = Some(super::HostConfigScreen::Overview);
            p.host_saving = true;
            p.host_error = Some("A's error".to_owned());
            p.connection_epoch
        })
    });

    // A -> B: A's host forms, which may hold its tokens, close and B's `device.list` starts.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_connection(Some(b.clone()), cx);
            assert_ne!(p.connection_epoch, a_epoch);
            assert!(p.host_config.is_none() && !p.host_saving && p.host_error.is_none());
            assert!(p.list_pending, "device.list asks B");
        });
    });

    // A fails its queued `device.list` now: B neither shows A's error nor stops waiting.
    a.close();
    rt.block_on(async { tokio::time::sleep(std::time::Duration::from_millis(50)).await });
    cx.run_until_parked();
    cx.update(|cx| {
        let p = panel.read(cx);
        assert_eq!(p.state_error, None, "A's failure stays off B");
        assert!(p.list_pending, "B's own device.list still decides");
        assert!(p.loading_for_test());
    });

    // B -> A: the same connection again is a new epoch, so A's older replies stay dropped.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let b_epoch = p.connection_epoch;
            p.set_connection(Some(a.clone()), cx);
            assert_ne!(p.connection_epoch, b_epoch);
            assert_ne!(p.connection_epoch, a_epoch);
        });
    });
    rt.shutdown_background();
}

#[gpui_kit::test]
fn the_same_healthy_connection_keeps_its_state(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (_window, panel) = mount(cx);
    let (a, _events) = dead_connection(&rt);
    cx.update(|cx| panel.update(cx, |p, cx| p.set_connection(Some(a.clone()), cx)));
    apply(cx, &panel, state("ready", 1));

    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let (stream, generation) = (p.stream_id, p.stream_generation);
            p.set_connection(Some(a.clone()), cx);
            assert_eq!((p.stream_id, p.stream_generation), (stream, generation));
            assert!(p.loaded, "a no-op sync keeps the state");

            // The same connection after the load failed: it subscribes again.
            p.state_error = Some("The device list did not answer.".to_owned());
            p.set_connection(Some(a.clone()), cx);
            assert_ne!(p.stream_generation, generation);
            assert_eq!(p.state_error, None);
            assert!(p.list_pending);
        });
    });
    rt.shutdown_background();
}

#[gpui_kit::test]
fn a_state_stream_that_ends_before_any_state_shows_an_error_and_retry(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    let (a, _events) = dead_connection(&rt);
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_connection(Some(a.clone()), cx);
            let generation = p.stream_generation;

            // `device.list` may still answer: no error yet, but the stream is gone.
            p.state_stream_ended(generation, Some("missing field `revision`".to_owned()), cx);
            assert_eq!(p.state_error, None);
            assert_eq!(p.stream_id, None);

            // A stream of an older subscription changes nothing.
            p.list_pending = false;
            p.state_stream_ended(generation.wrapping_sub(1), None, cx);
            assert_eq!(p.state_error, None);

            // Nothing left to answer: the load fails with the reason.
            p.state_stream_ended(generation, Some("missing field `revision`".to_owned()), cx);
            assert_eq!(
                p.state_error.as_deref(),
                Some("The device state could not be read: missing field `revision`")
            );
        });
    });
    let shown = labels(cx, window);
    assert!(cx.update(|cx| panel.read(cx).loading_for_test()));
    assert!(shown.iter().any(|l| l == "Retry"), "{shown:?}");
    assert!(!shown.iter().any(|l| l == "Finding devices…"), "{shown:?}");
    rt.shutdown_background();
}

/// A Mac VM candidate on a connection that never answers: enough to render and to start (and
/// stop) a session that keeps retrying.
fn vm_candidate(rt: &tokio::runtime::Runtime) -> super::ScreenCandidate {
    let (connection, _events) = dead_connection(rt);
    super::ScreenCandidate {
        key: "env-mac-vm-1".to_owned(),
        label: "mac-vm-1".to_owned(),
        host: Some("studio".to_owned()),
        server_environment_id: Some("env-mac-vm-1".to_owned()),
        connection: Some(connection),
        pending: None,
        current: false,
        kind: super::ScreenCandidateKind::Instance,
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
                outcome: super::vm_stream::VmProbeOutcome::Usable(
                    conn_client::screen::ScreenStatusResponse {
                        available: true,
                        enabled: true,
                        socket_present: true,
                        protocol_version: Some(1),
                    },
                ),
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
        "Dynamic",
        "Fit",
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
                mode: None,
                codec: conn_client::screen::ScreenCodec::H264,
            });
            p.vm.frame_epoch = Some(1);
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
    let toolbar = [
        "Dynamic",
        "Fit",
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
                mode: None,
                codec: conn_client::screen::ScreenCodec::H264,
            });
            p.vm.frame_epoch = Some(1);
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

#[gpui_kit::test]
fn find_vms_with_zero_candidates_shows_no_mac_vms_found(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    apply(cx, &panel, state("ready", 1));
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));

    // Before clicking Find VMs with zero candidates, the footer offers Find VMs and no empty
    // card clutters the panel.
    let before = labels(cx, window);
    assert!(
        before.iter().any(|l| l == "Find VMs"),
        "footer shows Find VMs: {before:?}"
    );
    assert!(
        !before.iter().any(|l| l == "No Mac VMs found on your nodes"),
        "empty notice stays hidden until Find VMs runs: {before:?}"
    );

    // Clicking Find VMs with zero candidates ends in the visible empty state.
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_find(cx)));
    let after = labels(cx, window);
    assert!(
        after.iter().any(|l| l == "Virtual Machines"),
        "section stays visible after Find VMs: {after:?}"
    );
    assert!(
        after.iter().any(|l| l == "No Mac VMs found on your nodes"),
        "shows empty state after Find VMs: {after:?}"
    );
}

#[gpui_kit::test]
fn rejected_and_connecting_instances_render_their_short_reasons(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    apply(cx, &panel, state("ready", 1));
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));
    let pending_candidate = |key: &str, label: &str| super::ScreenCandidate {
        key: key.to_owned(),
        label: label.to_owned(),
        host: Some("studio".to_owned()),
        server_environment_id: Some(key.to_owned()),
        connection: None,
        pending: None,
        current: false,
        kind: super::ScreenCandidateKind::Instance,
    };
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.vm.entries = vec![
                super::vm_stream::VmEntry {
                    candidate: pending_candidate("env-connecting", "task-538"),
                    outcome: super::vm_stream::VmProbeOutcome::Connecting,
                },
                super::vm_stream::VmEntry {
                    candidate: pending_candidate("env-off", "task-539"),
                    outcome: super::vm_stream::VmProbeOutcome::Rejected(
                        conn_client::screen::ScreenProbeRejection::ScreenSharingOff
                            .label()
                            .to_owned(),
                    ),
                },
                super::vm_stream::VmEntry {
                    candidate: pending_candidate("env-unauth", "task-540"),
                    outcome: super::vm_stream::VmProbeOutcome::Rejected(
                        conn_client::screen::ScreenProbeRejection::NotAuthorized
                            .label()
                            .to_owned(),
                    ),
                },
            ];
            cx.notify();
        });
    });
    let shown = labels(cx, window);
    assert!(
        shown.iter().any(|l| l == "task-538 · Connecting…"),
        "{shown:?}"
    );
    assert!(
        shown.iter().any(|l| l == "task-539 · Screen sharing off"),
        "{shown:?}"
    );
    assert!(
        shown.iter().any(|l| l == "task-540 · Not authorized"),
        "{shown:?}"
    );
}

#[gpui_kit::test]
fn pending_failure_replaces_connecting_and_connect_resumes_probe(cx: &mut TestAppContext) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    cx.executor().allow_parking();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");

    // Loopback screen status stub that answers /.well-known/t3/environment and /api/screen/status.
    let status_url = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&buf[..n]);
                    let body = if head.starts_with("GET /.well-known/t3/environment") {
                        r#"{"environmentId":"env-581"}"#
                    } else if head.starts_with("GET /api/screen/status") {
                        r#"{"available":true,"enabled":true,"socketPresent":true,"protocolVersion":1}"#
                    } else {
                        "{}"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        url::Url::parse(&format!("http://{addr}")).expect("url")
    });

    let (window, panel) = mount(cx);
    apply(cx, &panel, state("ready", 1));
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));

    let make = |connection: Option<conn_client::Connection>, pending: Option<&str>| {
        super::ScreenCandidate {
            key: "env-581".to_owned(),
            label: "task-581".to_owned(),
            host: Some("studio".to_owned()),
            server_environment_id: Some("env-581".to_owned()),
            connection,
            pending: pending.map(str::to_owned),
            current: false,
            kind: super::ScreenCandidateKind::Instance,
        }
    };

    // 1. Connecting while pairing/connecting with no pending failure.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_screen_candidates(vec![make(None, None)], cx);
        });
    });
    cx.run_until_parked();
    let shown = labels(cx, window);
    assert!(
        shown.iter().any(|l| l == "task-581 · Connecting…"),
        "initial state should be Connecting…: {shown:?}"
    );

    // 2. Pending failure turns the row into Rejected with that reason.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_screen_candidates(vec![make(None, Some("Certificate mismatch"))], cx);
        });
    });
    cx.run_until_parked();
    let shown = labels(cx, window);
    assert!(
        shown.iter().any(|l| l == "task-581 · Certificate mismatch"),
        "pending failure must replace Connecting…: {shown:?}"
    );

    // 3. A later successful connect moves it on to a normal probe and opens as a usable VM.
    let (conn, _events) = conn_client::Connection::start(
        conn_client::ServerConfig {
            http_base_url: status_url,
            credential: conn_client::Credential::Bearer("tok".to_owned()),
        },
        rt.handle(),
    );
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_screen_candidates(vec![make(Some(conn), None)], cx);
        });
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        cx.run_until_parked();
        let shown = labels(cx, window);
        if shown.iter().any(|l| l == "Open task-581 screen") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "connected candidate must probe to usable row: {shown:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    rt.shutdown_background();
}

#[gpui_kit::test]
fn passes_the_annotator_hotkey_only_to_a_focused_connected_vm(cx: &mut TestAppContext) {
    use super::vm_stream::{VmEvent, VmStatus};
    use conn_client::screen::{KeyPhase, ScreenClientMessage, mods};
    use conn_video::distributed::UserInfo;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let (window, panel) = mount(cx);
    open_vm(cx, window, &panel, vm_candidate(&rt));
    // ⌥⌘A, as the Annotator registers it.
    let chord = UserInfo::from([
        ("keyCode".to_owned(), 0x00),
        ("modifiers".to_owned(), 0x900),
    ]);
    let tap = |phase| ScreenClientMessage::Key {
        epoch: 1,
        phase,
        key: "a".to_owned(),
        mods: mods::COMMAND | mods::OPTION,
    };
    cx.update_window(window, |_, _window, cx| {
        panel.update(cx, |p, cx| {
            let forward = |p: &mut DevicePanel,
                           capture: bool,
                           cx: &mut gpui_kit::Context<'_, DevicePanel>| {
                p.vm_set_capture(capture, cx);
                p.vm.sent.borrow_mut().clear();
                p.vm_forward_hotkey(&chord);
                p.vm.sent.take()
            };

            // Not focused, and the session never connected: nothing goes out.
            p.vm.in_key_window = false;
            p.vm.status = VmStatus::Connecting(None);
            p.vm_announce_focus();
            assert!(forward(p, false, cx).is_empty(), "unfocused, no session");
            p.vm.in_key_window = true;
            p.vm_announce_focus();
            assert!(forward(p, true, cx).is_empty(), "focused, no session");
            assert!(p.vm.announced.is_empty(), "no session: nothing announced");
            p.vm.status = VmStatus::Connected;
            p.vm.in_key_window = false;
            p.vm_announce_focus();
            assert!(forward(p, true, cx).is_empty(), "connected, unfocused");
            assert!(p.vm.announced.is_empty(), "unfocused: nothing announced");

            // Focused on a connected session: exactly one down/up pair, capture on or off.
            p.vm.in_key_window = true;
            p.vm_announce_focus();
            assert_eq!(p.vm.announced, vec![true], "focus is announced once");
            for capture in [false, true] {
                assert_eq!(
                    forward(p, capture, cx),
                    vec![tap(KeyPhase::Down), tap(KeyPhase::Up)],
                    "one key press with capture {capture}"
                );
            }
            let unmapped = UserInfo::from([
                ("keyCode".to_owned(), 0x37),
                ("modifiers".to_owned(), 0x900),
            ]);
            p.vm.sent.borrow_mut().clear();
            p.vm_forward_hotkey(&unmapped);
            assert!(
                p.vm.sent.take().is_empty(),
                "an unmapped key code is ignored"
            );
            p.vm_announce_focus();
            assert_eq!(p.vm.announced, vec![true], "no duplicate announcement");

            // A reconnect: unfocused until the new socket has a config and a frame of it.
            p.vm_apply_event(VmEvent::Status(VmStatus::Connecting(None)), cx);
            assert_eq!(
                p.vm.announced,
                vec![true, false],
                "reconnecting loses focus"
            );
            p.vm_apply_event(VmEvent::Status(VmStatus::Connected), cx);
            assert_eq!(p.vm.announced, vec![true, false], "no epoch yet");
            assert!(
                forward(p, false, cx).is_empty(),
                "no epoch: nothing forwarded"
            );
            p.vm.config = Some(super::vm_stream::VmConfig {
                epoch: 1,
                logical_width: 1440,
                logical_height: 900,
                encoded_width: 1440,
                encoded_height: 900,
                mode: None,
                codec: conn_client::screen::ScreenCodec::H264,
            });
            p.vm.frame_epoch = Some(1);
            p.vm_announce_focus();
            assert_eq!(p.vm.announced, vec![true, false, true], "reconnected");

            // Hiding the panel stops the session and loses focus; teardown posts nothing more.
            p.set_visible(false, cx);
            assert_eq!(p.vm.announced, vec![true, false, true, false], "hidden");
            assert!(
                forward(p, false, cx).is_empty(),
                "hidden: nothing forwarded"
            );
            p.vm.shutdown();
            assert_eq!(
                p.vm.announced,
                vec![true, false, true, false],
                "teardown after hide: no duplicate"
            );
        });
    })
    .expect("window");
    rt.shutdown_background();
}

#[gpui_kit::test]
fn panel_teardown_announces_lost_focus(cx: &mut TestAppContext) {
    use super::vm_stream::VmStatus;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let (window, panel) = mount(cx);
    open_vm(cx, window, &panel, vm_candidate(&rt));
    cx.update(|cx| {
        panel.update(cx, |p, _cx| {
            p.vm.status = VmStatus::Connected;
            p.vm.in_key_window = true;
            p.vm_announce_focus();
            p.vm.shutdown();
            assert_eq!(p.vm.announced, vec![true, false], "teardown loses focus");
        });
    });
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    rt.shutdown_background();
}

#[test]
fn only_an_uncancelled_stream_is_live() {
    use super::stream_live;
    assert!(!stream_live(None, None), "no session");
    assert!(stream_live(Some(false), None), "a live device stream");
    assert!(stream_live(None, Some(false)), "a live Mac screen");
    assert!(!stream_live(Some(true), Some(true)), "both cancelled");
    assert!(stream_live(Some(true), Some(false)));
}

#[gpui_kit::test]
fn a_panel_without_a_stream_has_no_active_stream(cx: &mut TestAppContext) {
    let (_window, panel) = mount(cx);
    assert!(!cx.read(|cx| panel.read(cx).has_active_stream()));
}
