//! Headless renders of the Devices panel and its Remote Control sessions.

use conn_client::screen::{KeyPhase, ScreenClientMessage, mods};
use conn_theme::Tokens;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds,
    WindowOptions, px, size,
};
use serde_json::json;

use super::DevicePanel;
use super::vm_session::RemoteControlSession;
use super::vm_stream::{VmEvent, VmStatus};
use conn_ui::theme::apply_kit_theme;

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
            cx.new(|cx| DevicePanel::new(tokens, Default::default(), window, cx))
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

/// A runtime that runs nothing by itself.
fn idle_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}
/// Names one more read of the registry ([`crate::DeviceFleet::read`]).
fn next_read() -> u64 {
    static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A loopback Hub that never grants a session.
fn vm_candidate(rt: &tokio::runtime::Runtime) -> super::ScreenCandidate {
    let hub = conn_orbit::OrbitHub::with_base_url("http://127.0.0.1:9").expect("test Hub");
    super::ScreenCandidate {
        instance_id: 1,
        label: "mac-vm-1".to_owned(),
        host: Some("studio".to_owned()),
        current: false,
        runtime: rt.handle().clone(),
        hub: conn_orbit::OrbitFleetClient::new(std::sync::Arc::new(hub)),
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
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));
    let candidate = vm_candidate(&rt);
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_screen_candidates(vec![candidate.clone()], cx);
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
    for expected in ["mac-vm-1", "Disconnect"] {
        assert_eq!(
            open.iter().filter(|l| *l == expected).count(),
            1,
            "{open:?}"
        );
    }
    for removed in [
        "studio",
        "Capture shortcuts",
        "Dynamic",
        "Fit",
        "⌘Tab",
        "⌘Space",
        "Paste",
        "Copy",
        "Refresh",
        "Unplug",
    ] {
        assert!(!open.iter().any(|l| l == removed), "{open:?}");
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
        cx.update(|cx| panel.read(cx).vm_session().stream.is_some()),
        "a visible selected VM streams"
    );

    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(false, cx)));
    assert!(
        cx.update(|cx| panel.read(cx).vm_session().stream.is_none()),
        "hiding the panel stops the stream"
    );
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    assert!(
        cx.update(|cx| panel.read(cx).vm.selected_key().is_none()),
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
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |p, cx| {
            p.vm_open(candidate, window, cx);
            p.vm_session_mut()
                .stream
                .as_mut()
                .expect("open stream")
                .sent = Some(p.vm.sent.clone());
            p.vm_session_mut().status = VmStatus::Connected;
            p.vm_session_mut().config = Some(super::vm_stream::VmConfig {
                epoch: 1,
                logical_width: 1440,
                logical_height: 900,
                encoded_width: 1440,
                encoded_height: 900,
                mode: None,
                codec: conn_client::screen::ScreenCodec::H264,
            });
            p.vm_session_mut().frame_epoch = Some(1);
        });
    })
    .expect("window");
}

impl DevicePanel {
    /// The session of the panel's thread, or of the target it last connected.
    fn vm_session_key(&self) -> String {
        self.vm.selected_key().cloned().unwrap_or_else(|| {
            self.vm
                .sessions
                .iter()
                .max_by_key(|(_, session)| session.stream_gen)
                .map(|(key, _)| key.clone())
                .expect("a session")
        })
    }

    fn vm_session(&self) -> &RemoteControlSession {
        &self.vm.sessions[&self.vm_session_key()]
    }

    fn vm_session_mut(&mut self) -> &mut RemoteControlSession {
        let key = self.vm_session_key();
        self.vm.sessions.get_mut(&key).expect("a session")
    }

    fn vm_shown_event(&mut self, event: VmEvent, cx: &mut gpui_kit::Context<'_, Self>) {
        let key = self.vm_session_key();
        self.vm_apply_event(&key, event, cx);
    }

    /// The viewport painted a frame of epoch 1 of the shown session.
    fn vm_shown_painted(&mut self, generation: u64, cx: &mut gpui_kit::Context<'_, Self>) {
        let id = self.vm_session().id();
        self.vm_painted(&id, 1, generation, cx);
    }
}

fn vm_event(cx: &mut TestAppContext, panel: &Entity<DevicePanel>, event: VmEvent) {
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.vm_shown_event(event, cx);
            cx.notify();
        })
    });
}

fn live_vm(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
) -> (AnyWindowHandle, Entity<DevicePanel>) {
    let (window, panel) = mount_wide(cx, 420.0);
    open_vm(cx, window, &panel, vm_candidate(rt));
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .expect("window");
    (window, panel)
}

fn sent(cx: &TestAppContext, panel: &Entity<DevicePanel>) -> Vec<ScreenClientMessage> {
    cx.read(|cx| panel.read(cx).vm.sent.take())
}

fn key_up(cx: &mut TestAppContext, window: AnyWindowHandle, key: &'static str) {
    let keystroke = gpui_kit::Keystroke::parse(key).expect("keystroke");
    gpui_kit::VisualTestContext::from_window(window, cx)
        .simulate_event(gpui_kit::KeyUpEvent { keystroke });
}

fn command_key(key: &str, phase: KeyPhase) -> ScreenClientMessage {
    ScreenClientMessage::Key {
        epoch: 1,
        phase,
        key: key.to_owned(),
        mods: mods::COMMAND,
    }
}

fn advance(cx: &TestAppContext, millis: u64) {
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(millis));
    cx.run_until_parked();
}

fn blur(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| {
        window.blur(cx);
        window.render_frame(cx);
    })
    .expect("window");
    cx.run_until_parked();
}

gpui_kit::actions!(vm_tests, [HostShortcut]);

#[gpui_kit::test]
fn focused_vm_intercepts_conn_mac_shortcuts_only_with_a_visible_epoch(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    // Conn also checks this context before handling root-level thread shortcuts.
    let vm_context = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.context_stack()
                .iter()
                .any(|context| context.contains("VmScreen"))
        })
        .expect("window")
    };
    assert!(vm_context(cx));
    let host = std::rc::Rc::new(std::cell::Cell::new(0));
    cx.update(|cx| {
        let host = host.clone();
        cx.bind_keys(
            ["cmd-w", "cmd-q", "cmd-t"]
                .map(|key| gpui_kit::KeyBinding::new(key, HostShortcut, None)),
        );
        cx.on_action(move |_: &HostShortcut, _| host.set(host.get() + 1));
    });
    for (shortcut, key) in [("cmd-w", "w"), ("cmd-q", "q"), ("cmd-t", "t")] {
        cx.simulate_keystrokes(window, shortcut);
        key_up(cx, window, shortcut);
        assert_eq!(
            sent(cx, &panel),
            [
                command_key(key, KeyPhase::Down),
                command_key(key, KeyPhase::Up)
            ]
        );
    }
    assert_eq!(host.get(), 0);
    cx.update(|cx| panel.update(cx, |p, _| p.vm_session_mut().frame_epoch = None));
    assert!(!vm_context(cx));
    cx.simulate_keystrokes(window, "cmd-w cmd-q cmd-t");
    assert_eq!(host.get(), 3);
    assert!(sent(cx, &panel).is_empty());
    cx.update(|cx| panel.update(cx, |p, _| p.vm_session_mut().frame_epoch = Some(1)));
    blur(cx, window);
    assert!(!vm_context(cx));
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    cx.simulate_keystrokes(window, "cmd-w cmd-q cmd-t");
    assert_eq!(host.get(), 6);
    assert!(sent(cx, &panel).is_empty());
}

#[gpui_kit::test]
fn command_release_finishes_shortcuts_if_appkit_omits_key_up(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    cx.simulate_keystrokes(window, "cmd-c");
    gpui_kit::VisualTestContext::from_window(window, cx)
        .simulate_event(gpui_kit::ModifiersChangedEvent::default());
    advance(cx, 250);
    assert_eq!(
        sent(cx, &panel),
        [
            command_key("c", KeyPhase::Down),
            ScreenClientMessage::Key {
                epoch: 1,
                phase: KeyPhase::Up,
                key: "c".into(),
                mods: 0
            },
            ScreenClientMessage::GetClipboard,
        ]
    );
    key_up(cx, window, "c");
    advance(cx, 300);
    assert!(
        sent(cx, &panel).is_empty(),
        "a late key-up must not copy twice"
    );
    cx.simulate_keystrokes(window, "cmd-x");
    key_up(cx, window, "cmd-x");
    advance(cx, 300);
    assert_eq!(
        sent(cx, &panel),
        [
            command_key("x", KeyPhase::Down),
            command_key("x", KeyPhase::Up)
        ]
    );
}

#[gpui_kit::test]
fn window_deactivation_releases_held_keys_and_cancels_copy(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    cx.simulate_keystrokes(window, "cmd-c");
    key_up(cx, window, "cmd-c");
    cx.simulate_keystrokes(window, "cmd-t");
    assert_eq!(
        sent(cx, &panel).last(),
        Some(&command_key("t", KeyPhase::Down))
    );
    gpui_kit::VisualTestContext::from_window(window, cx).deactivate_window();
    advance(cx, 300);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    assert_eq!(
        cx.read(|cx| panel.read(cx).vm.announced.clone()),
        [true, false]
    );
}

#[gpui_kit::test]
fn hiding_switching_and_disconnecting_release_the_old_vm(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(false, cx)));
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll], "hide");
    open_vm(cx, window, &panel, vm_candidate(&rt));
    cx.simulate_keystrokes(window, "cmd-c");
    key_up(cx, window, "cmd-c");
    assert_eq!(
        sent(cx, &panel),
        [
            command_key("c", KeyPhase::Down),
            command_key("c", KeyPhase::Up)
        ]
    );
    let mut next = vm_candidate(&rt);
    next.instance_id = 2;
    open_vm(cx, window, &panel, next);
    advance(cx, 300);
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::ReleaseAll],
        "switch cancels delayed copy"
    );
    cx.update_window(window, |_, w, cx| w.click("vm-disconnect", cx))
        .expect("window");
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::ReleaseAll],
        "disconnect"
    );
    assert!(cx.read(|cx| panel.read(cx).vm.selected_key().is_none()));
}

#[gpui_kit::test]
fn paste_taps_command_v_only_after_ack_and_ignores_timeout_and_blur(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("host".into())));
    let paste = |cx: &mut TestAppContext| {
        cx.simulate_keystrokes(window, "cmd-v");
        key_up(cx, window, "cmd-v");
        assert_eq!(
            sent(cx, &panel),
            [ScreenClientMessage::SetClipboard {
                text: "host".into()
            }]
        );
    };
    paste(cx);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(
        sent(cx, &panel),
        [
            command_key("v", KeyPhase::Down),
            command_key("v", KeyPhase::Up)
        ]
    );
    paste(cx);
    advance(cx, 1501);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert!(sent(cx, &panel).is_empty());
    assert!(
        labels(cx, window)
            .iter()
            .any(|l| l == "The VM did not confirm the clipboard; nothing pasted.")
    );
    paste(cx);
    blur(cx, window);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
}

#[gpui_kit::test]
fn command_c_fetches_the_guest_clipboard_after_key_up_without_a_note(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    cx.simulate_keystrokes(window, "cmd-c");
    advance(cx, 300);
    assert_eq!(sent(cx, &panel), [command_key("c", KeyPhase::Down)]);
    key_up(cx, window, "cmd-c");
    advance(cx, 249);
    assert_eq!(sent(cx, &panel), [command_key("c", KeyPhase::Up)]);
    advance(cx, 1);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::GetClipboard]);
    vm_event(cx, &panel, VmEvent::Clipboard("guest".into()));
    let clipboard = |cx: &mut TestAppContext| {
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
    };
    assert_eq!(clipboard(cx).as_deref(), Some("guest"));
    assert!(!labels(cx, window).iter().any(|l| l.contains("Copied")));
    cx.simulate_keystrokes(window, "cmd-c");
    key_up(cx, window, "c");
    advance(cx, 250);
    assert_eq!(
        sent(cx, &panel).last(),
        Some(&ScreenClientMessage::GetClipboard)
    );
    blur(cx, window);
    vm_event(cx, &panel, VmEvent::Clipboard("late".into()));
    assert_eq!(clipboard(cx).as_deref(), Some("guest"));
}

#[gpui_kit::test]
fn vm_toolbar_fits_420_points_and_offers_no_display_mode(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    let check = |cx: &mut TestAppContext, status: &str, extra: Option<&str>| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            let elements = w.elements();
            let mut expected = vec![status, "mac-vm-1"];
            expected.extend(extra);
            expected.push("Disconnect");
            let toolbar = elements
                .iter()
                .find(|e| e.label() == Some("VM screen toolbar"))
                .expect("toolbar")
                .bounds();
            assert_eq!(toolbar.size.height, px(37.), "28 + 2 * 4 and its line");
            let mut placed = Vec::new();
            for element in elements
                .iter()
                .filter(|e| e.bounds().center().y < toolbar.bottom())
            {
                let Some(label) = element.label() else {
                    continue;
                };
                if label == "VM screen toolbar" {
                    continue;
                }
                let bounds = element.bounds();
                assert!(
                    bounds.left() >= px(0.) && bounds.right() <= px(420.),
                    "{label} {bounds:?}"
                );
                match label {
                    "Disconnect" => assert_eq!(bounds.size, size(px(24.), px(24.))),
                    "mac-vm-1" => {
                        assert_eq!(element.description(), Some(status));
                        // Its container stands 4 px from the edge and from the next control.
                        assert_eq!(bounds.left(), px(6.));
                        if extra.is_none() {
                            assert_eq!(bounds.right(), px(420. - 4. - 28. - 4. - 2.));
                        }
                    }
                    s if s == status => {
                        assert_eq!(element.role(), Some(gpui_kit::Role::Status));
                        assert_eq!(bounds.size, size(px(1.), px(1.)), "read, not drawn");
                    }
                    _ => {}
                }
                placed.push((bounds.left(), label));
            }
            placed.sort_by(|a, b| a.0.partial_cmp(&b.0).expect("coordinates"));
            assert_eq!(
                placed.iter().map(|(_, label)| *label).collect::<Vec<_>>(),
                expected
            );
            assert!(w.find_all_by_role(gpui_kit::Role::Switch).is_empty());
        })
        .expect("window");
    };
    check(cx, "Connected", None);
    // A helper with raw input on a Mac without the grant: the permission button shows too.
    let mut hello = vm_hello(false);
    hello.raw_input = true;
    vm_event(cx, &panel, VmEvent::Hello(hello));
    check(cx, "Connected", Some(super::vm_capture::PERMISSION_LABEL));
    // The one viewer always controls: a hello adds no control button.
    vm_event(cx, &panel, VmEvent::Hello(vm_hello(false)));
    check(cx, "Connected", None);
    vm_event(
        cx,
        &panel,
        VmEvent::Status(VmStatus::Disconnected("taken over".into())),
    );
    check(cx, "Disconnected", Some("Reconnect"));
    assert!(labels(cx, window).iter().any(|l| l == "taken over"));
}

#[gpui_kit::test]
fn typed_text_waits_for_macos_to_compose_it(cx: &mut TestAppContext) {
    use gpui_kit::{EntityInputHandler as _, InputEvent as _, KeyDownEvent, Keystroke};
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    cx.update_window(window, |_, window, cx| {
        // Option+E on a US layout includes an accent and a no-break space. Leave
        // both it and printable characters to the text input handler.
        for (key, ch) in [("alt-e", "´\u{a0}"), ("a", "a")] {
            let mut keystroke = Keystroke::parse(key).expect("keystroke");
            keystroke.key_char = Some(ch.to_owned());
            let down = KeyDownEvent {
                keystroke,
                is_held: false,
                prefer_character_input: false,
            };
            assert!(
                window
                    .dispatch_event(down.to_platform_input(), cx)
                    .propagate
            );
        }
        assert!(window.dispatch_keystroke(Keystroke::parse("enter").expect("enter"), cx));
        panel.update(cx, |p, cx| {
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
            assert_eq!(
                p.vm.sent.take(),
                [
                    ScreenClientMessage::Key {
                        epoch: 1,
                        phase: KeyPhase::Down,
                        key: "enter".into(),
                        mods: 0
                    },
                    ScreenClientMessage::Text {
                        epoch: 1,
                        text: "é".into()
                    },
                ]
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

/// Selects `candidate` on a hidden panel: the VM state of an open screen, with no session
/// running, so no tokio thread wakes a GPUI task during the test.
fn select_vm(
    cx: &mut TestAppContext,
    panel: &Entity<DevicePanel>,
    candidate: super::ScreenCandidate,
) {
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_visible(false, cx);
            let target = super::vm_stream::ScreenTarget::from(candidate);
            let key = target.key();
            p.vm.sessions
                .insert(key.clone(), RemoteControlSession::new(target));
            p.vm.select_for_test(key);
            p.vm_session_mut().config = Some(super::vm_stream::VmConfig {
                epoch: 1,
                logical_width: 1440,
                logical_height: 900,
                encoded_width: 1440,
                encoded_height: 900,
                mode: None,
                codec: conn_client::screen::ScreenCodec::H264,
            });
            p.vm_session_mut().frame_epoch = Some(1);
        })
    });
}

#[gpui_kit::test]
fn only_a_pending_copy_reaches_the_host_clipboard(cx: &mut TestAppContext) {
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
        cx.update(|cx| panel.update(cx, |p, cx| p.vm_shown_event(event, cx)));
    };
    deliver(cx, "unsolicited");
    assert_eq!(clipboard(cx), None, "a reply nobody asked for is dropped");

    cx.update(|cx| panel.update(cx, |p, _| p.vm_session_mut().copy_sent()));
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
            p.vm_session_mut().copy_sent();
            p.vm_shown_event(VmEvent::Status(VmStatus::Connecting(None)), cx);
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
            p.vm_session_mut().copy_sent();
            p.vm_close(cx);
            assert_eq!(p.vm_session().copy_pending, None, "closing forgets it");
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
    let selected =
        |cx: &mut TestAppContext| cx.update(|cx| panel.read(cx).vm.selected_key().is_some());
    let hand = |cx: &mut TestAppContext, list: Vec<super::ScreenCandidate>| {
        cx.update(|cx| panel.update(cx, |p, cx| p.set_screen_candidates(list, cx)));
    };
    select_vm(cx, &panel, candidate.clone());
    hand(cx, vec![candidate.clone()]);
    assert!(selected(cx), "the same target stays open");

    hand(cx, vec![vm_candidate(&rt)]);
    assert!(
        selected(cx),
        "a new snapshot of the same instance stays open"
    );

    let mut other = candidate.clone();
    other.instance_id = 2;
    hand(cx, vec![other]);
    assert!(
        !selected(cx),
        "another instance with the same label closes it"
    );

    select_vm(cx, &panel, candidate);
    hand(cx, Vec::new());
    assert!(!selected(cx), "a removed VM closes");
    rt.shutdown_background();
}

#[gpui_kit::test]
fn find_vms_with_zero_candidates_shows_no_mac_vms_found(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));

    // Before clicking Find VMs with zero candidates, the page offers Find VMs and no empty
    // card clutters the panel.
    let before = labels(cx, window);
    assert!(
        before.iter().any(|l| l == "Find VMs"),
        "the page shows Find VMs: {before:?}"
    );
    assert!(
        !before.iter().any(|l| l == "No Mac VMs found on your nodes"),
        "empty notice stays hidden until Find VMs runs: {before:?}"
    );

    // Clicking Find VMs with zero candidates ends in the visible empty state.
    cx.update_window(window, |_, window, cx| window.click("vm-find", cx))
        .expect("window");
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
fn a_displaced_viewer_stays_disconnected_when_the_panel_reopens(cx: &mut TestAppContext) {
    // The session never runs: a worker thread that drops it after the abort would close its
    // event channel and wake the panel from another thread.
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    let vm = vm_candidate(&rt);
    open_vm(cx, window, &panel, vm.clone());
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let status =
                super::vm_stream::VmStatus::Disconnected("taken over by another viewer".into());
            p.vm_shown_event(super::vm_stream::VmEvent::Status(status.clone()), cx);
            assert!(p.vm_session().stream.is_none());
            assert!(p.vm_session().frame_epoch.is_none());
            p.set_visible(false, cx);
            p.set_screen_candidates(vec![vm], cx);
            p.set_visible(true, cx);
            assert!(p.vm_session().stream.is_none());
            assert_eq!(p.vm_session().status, status);
        })
    });
    assert!(labels(cx, window).iter().any(|label| label == "Reconnect"));
    rt.shutdown_background();
}

#[gpui_kit::test]
fn passes_the_annotator_hotkey_only_to_a_focused_connected_vm(cx: &mut TestAppContext) {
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
            let forward = |p: &mut DevicePanel| {
                p.vm.sent.borrow_mut().clear();
                p.vm_forward_hotkey(&chord);
                p.vm.sent.take()
            };

            // Not focused, and the session never connected: nothing goes out.
            p.vm.in_key_window = false;
            p.vm_session_mut().status = VmStatus::Connecting(None);
            p.vm_announce_focus();
            assert!(forward(p).is_empty(), "unfocused, no session");
            p.vm.in_key_window = true;
            p.vm_announce_focus();
            assert!(forward(p).is_empty(), "focused, no session");
            assert!(p.vm.announced.is_empty(), "no session: nothing announced");
            p.vm_session_mut().status = VmStatus::Connected;
            p.vm.in_key_window = false;
            p.vm_announce_focus();
            assert!(forward(p).is_empty(), "connected, unfocused");
            assert!(p.vm.announced.is_empty(), "unfocused: nothing announced");

            // Focused on a connected session: exactly one down/up pair.
            p.vm.in_key_window = true;
            p.vm_announce_focus();
            assert_eq!(p.vm.announced, vec![true], "focus is announced once");
            assert_eq!(forward(p), vec![tap(KeyPhase::Down), tap(KeyPhase::Up)]);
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
            p.vm_shown_event(VmEvent::Status(VmStatus::Connecting(None)), cx);
            assert_eq!(
                p.vm.announced,
                vec![true, false],
                "reconnecting loses focus"
            );
            p.vm_shown_event(VmEvent::Status(VmStatus::Connected), cx);
            assert_eq!(p.vm.announced, vec![true, false], "no epoch yet");
            assert!(forward(p).is_empty(), "no epoch: nothing forwarded");
            p.vm_session_mut().config = Some(super::vm_stream::VmConfig {
                epoch: 1,
                logical_width: 1440,
                logical_height: 900,
                encoded_width: 1440,
                encoded_height: 900,
                mode: None,
                codec: conn_client::screen::ScreenCodec::H264,
            });
            p.vm_session_mut().frame_epoch = Some(1);
            p.vm_announce_focus();
            assert_eq!(p.vm.announced, vec![true, false, true], "reconnected");

            // Hiding the panel stops the session and loses focus; teardown posts nothing more.
            p.set_visible(false, cx);
            assert_eq!(p.vm.announced, vec![true, false, true, false], "hidden");
            assert!(forward(p).is_empty(), "hidden: nothing forwarded");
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
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let (window, panel) = mount(cx);
    open_vm(cx, window, &panel, vm_candidate(&rt));
    cx.update(|cx| {
        panel.update(cx, |p, _cx| {
            p.vm_session_mut().status = VmStatus::Connected;
            p.vm.in_key_window = true;
            p.vm_announce_focus();
            p.vm.shutdown();
            assert_eq!(p.vm.announced, vec![true, false], "teardown loses focus");
        });
    });
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    rt.shutdown_background();
}

/// Gives the shown thread a running simulator, as opening its row does.
fn open_simulator(cx: &mut TestAppContext, panel: &Entity<DevicePanel>) {
    let device = serde_json::from_value(json!({
        "id": "sim-1", "platform": "ios", "name": "iPhone", "running": true,
    }))
    .expect("device");
    cx.update(|cx| panel.update(cx, |p, cx| p.select_device("mini", device, cx)));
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

mod devices_native;
mod devices_streams;
mod hub_hosts;
#[expect(dead_code, reason = "only conn-app's tests read the presses")]
mod mac_screen;
mod vm_capture;
mod vm_pool;

/// The socket's first Dynamic size goes out at once; only later resizes wait out the debounce.
#[gpui_kit::test]
fn the_first_dynamic_size_goes_at_once_and_later_resizes_debounce(cx: &mut TestAppContext) {
    use conn_client::screen::ScreenDisplayMode;
    let rt = idle_runtime();
    let (_window, panel) = live_vm(cx, &rt);
    let _ = sent(cx, &panel);
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            assert!(p.vm.viewport.get().is_some(), "the viewport was laid out");
            p.vm_session_mut().configured = true;
            p.vm_session_mut().requested_size = None;
            p.vm_viewport_resized(cx);
        })
    });
    let first = sent(cx, &panel);
    assert!(
        matches!(
            first.as_slice(),
            [ScreenClientMessage::Configure {
                mode: Some(ScreenDisplayMode::Dynamic),
                ..
            }]
        ),
        "no 200 ms wait before the first size: {first:?}"
    );
    widen(cx, &panel, 100.);
    advance(cx, 199);
    assert!(sent(cx, &panel).is_empty(), "a later resize waits 200 ms");
    advance(cx, 1);
    assert!(matches!(
        sent(cx, &panel).as_slice(),
        [ScreenClientMessage::Configure { .. }]
    ));
}

fn vm_config(
    epoch: u64,
    mode: Option<conn_client::screen::ScreenDisplayMode>,
) -> super::vm_stream::VmConfig {
    super::vm_stream::VmConfig {
        epoch,
        logical_width: 1440,
        logical_height: 900,
        encoded_width: 2880,
        encoded_height: 1800,
        mode,
        codec: conn_client::screen::ScreenCodec::H264,
    }
}

/// The shown session's socket asks for its first size.
fn ask_for_size(cx: &mut TestAppContext, panel: &Entity<DevicePanel>) {
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.vm_session_mut().requested_size = None;
            p.vm_viewport_resized(cx);
        })
    });
}

/// The viewport of the shown session gets `by` points wider.
fn widen(cx: &mut TestAppContext, panel: &Entity<DevicePanel>, by: f32) {
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let mut bounds = p.vm.viewport.get().expect("viewport");
            bounds.size.width += px(by);
            p.vm.viewport.set(Some(bounds));
            p.vm_viewport_resized(cx);
        })
    });
}

/// A helper that cannot resize names no mode: its own display is fitted, and said so. Neither its answer nor the notice
/// asks for a size again. Input waits for the new epoch's picture.
#[gpui_kit::test]
fn a_mac_that_cannot_resize_is_fitted_and_not_asked_in_a_loop(cx: &mut TestAppContext) {
    use conn_client::screen::ScreenDisplayMode;
    let rt = idle_runtime();
    let (window, panel) = parkable_vm(cx, &rt, true);
    let _ = sent(cx, &panel);
    let epoch = |cx: &TestAppContext| cx.read(|cx| panel.read(cx).vm_epoch());
    let fitted = |cx: &mut TestAppContext| {
        labels(cx, window)
            .iter()
            .any(|label| label == super::vm_session::CANNOT_RESIZE)
    };
    ask_for_size(cx, &panel);
    let asked = |messages: &[ScreenClientMessage]| {
        matches!(
            messages,
            [ScreenClientMessage::Configure {
                mode: Some(ScreenDisplayMode::Dynamic),
                ..
            }]
        )
    };
    assert!(asked(&sent(cx, &panel)));
    assert_eq!(epoch(cx), Some(1));

    // The notice under the bar takes its height from the viewport, not from the size to ask for.
    vm_event(cx, &panel, VmEvent::Config(vm_config(2, None)));
    assert!(fitted(cx));
    assert_eq!(epoch(cx), None, "the picture is still the old epoch's");
    cx.simulate_keystrokes(window, "enter");
    assert!(sent(cx, &panel).is_empty(), "so nothing is typed into it");
    advance(cx, 200);
    assert!(sent(cx, &panel).is_empty(), "the notice is no other size");
    vm_event(cx, &panel, VmEvent::Config(vm_config(3, None)));
    assert!(fitted(cx), "the notice stays");
    advance(cx, 5000);
    assert!(sent(cx, &panel).is_empty(), "the answer asks nothing again");

    // The pointer still maps to the fitted 16:10 frame: its middle is the desktop's.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let id = p.vm_session().id();
            p.vm_painted(&id, 3, 0, cx);
            assert_eq!(p.vm_epoch(), Some(3));
            let view = p.vm.viewport.get().expect("viewport");
            let (x, y) = p.vm_point(view.center(), false).expect("in the frame");
            assert!((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01, "{x} {y}");
            let corner = view.origin + gpui_kit::point(px(2.), px(2.));
            assert_eq!(p.vm_point(corner, false), None, "above the fitted frame");
        })
    });

    show(cx, &panel, false);
    show(cx, &panel, true);
    let _ = labels(cx, window);
    advance(cx, 1000);
    assert_eq!(
        sent(cx, &panel),
        [
            ScreenClientMessage::ReleaseAll,
            ScreenClientMessage::Pause,
            ScreenClientMessage::Resume
        ],
        "nor does a resume at the same size"
    );
}

/// A notice belongs to the socket and epoch that raised it.
#[gpui_kit::test]
fn a_reconnect_or_new_config_clears_the_old_notice(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (_window, panel) = live_vm(cx, &rt);
    let note = |cx: &mut TestAppContext| cx.read(|cx| panel.read(cx).vm_session().note.clone());
    vm_event(cx, &panel, VmEvent::VideoIssue("decoder stalled".into()));
    assert_eq!(note(cx).as_deref(), Some("decoder stalled"));
    vm_event(
        cx,
        &panel,
        VmEvent::Config(super::vm_stream::VmConfig {
            epoch: 2,
            logical_width: 1440,
            logical_height: 900,
            encoded_width: 2880,
            encoded_height: 1800,
            mode: Some(conn_client::screen::ScreenDisplayMode::Dynamic),
            codec: conn_client::screen::ScreenCodec::Hevc,
        }),
    );
    assert_eq!(note(cx), None, "a new config");
    vm_event(cx, &panel, VmEvent::VideoIssue("decoder stalled".into()));
    vm_event(cx, &panel, VmEvent::Status(VmStatus::Connecting(None)));
    assert_eq!(note(cx), None, "a reconnect");
}

/// The lock notice follows each `hello` of the running session, and a reconnect does not show
/// the last socket's. A repeated `hello` asks the helper for nothing, so an update costs no new
/// epoch.
#[gpui_kit::test]
fn the_lock_notice_follows_the_mac_without_a_reconnect(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = parkable_vm(cx, &rt, true);
    let hello = |cx: &mut TestAppContext, locked: bool| {
        let mut hello = vm_hello(true);
        hello.screen_locked = locked;
        vm_event(cx, &panel, VmEvent::Hello(hello));
        vm_event(cx, &panel, VmEvent::Status(VmStatus::Connected));
    };
    let shown = |cx: &mut TestAppContext| {
        let labels = labels(cx, window);
        assert!(
            !labels.iter().any(|l| l.contains("VM's screen is locked")),
            "a host Mac is no VM: {labels:?}"
        );
        labels.iter().any(|l| l == super::vm_screen::SCREEN_LOCKED)
    };
    assert!(!shown(cx), "unlocked");
    hello(cx, true);
    assert!(shown(cx), "the Mac locks");
    hello(cx, false);
    assert!(!shown(cx), "the Mac unlocks");
    hello(cx, true);
    assert!(shown(cx), "and locks again");
    assert_eq!(sent(cx, &panel), [], "no second configure");

    // The next socket's helper wakes the display and says `hello` once that settled.
    vm_event(cx, &panel, VmEvent::Status(VmStatus::Connecting(None)));
    assert!(!shown(cx), "not the last socket's state while connecting");
    hello(cx, false);
    assert!(!shown(cx), "the wake cleared the lock shield");

    // A helper from before the updates says `hello` once: its state stands.
    let mut old = vm_hello(false);
    old.screen_locked = true;
    vm_event(cx, &panel, VmEvent::Hello(old));
    assert!(shown(cx), "an older helper's only hello");
}

/// The shell's view of the panel: whose it is, shown, and uncovered by an overlay.
fn view(
    cx: &mut TestAppContext,
    panel: &Entity<DevicePanel>,
    owner: Option<conn_state::PanelOwner>,
    shown: bool,
    uncovered: bool,
) {
    let view = super::DeviceView {
        owner,
        shown,
        uncovered,
    };
    cx.update(|cx| panel.update(cx, |p, cx| p.set_view(view, cx)));
}

fn vm_hello(pause: bool) -> super::vm_stream::VmHello {
    vm_hello_capturing(pause, true)
}

fn vm_hello_capturing(pause: bool, screen_capture: bool) -> super::vm_stream::VmHello {
    super::vm_stream::VmHello {
        tcc: conn_client::screen::ScreenTccStatus {
            screen_capture,
            accessibility: true,
            post_events: true,
        },
        screen_locked: false,
        secure_input: false,
        raw_input: false,
        pause,
    }
}

/// A connected [`live_vm`] whose helper's `hello` reports `pause` as given.
fn parkable_vm(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
    pause: bool,
) -> (AnyWindowHandle, Entity<DevicePanel>) {
    let (window, panel) = live_vm(cx, rt);
    vm_event(cx, &panel, VmEvent::Hello(vm_hello(pause)));
    // The new socket's `configure`.
    let _ = sent(cx, &panel);
    (window, panel)
}

fn show(cx: &mut TestAppContext, panel: &Entity<DevicePanel>, visible: bool) {
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(visible, cx)));
}

/// The panel's running sessions by target, and whether each is parked.
fn pool(cx: &TestAppContext, panel: &Entity<DevicePanel>) -> Vec<(String, bool)> {
    cx.read(|cx| {
        let mut pool: Vec<_> = panel
            .read(cx)
            .vm
            .sessions
            .iter()
            .filter_map(|(key, s)| Some((key.clone(), s.stream.as_ref()?.is_parked())))
            .collect();
        pool.sort();
        pool
    })
}

/// Whether the panel's one session runs, and whether it is parked.
fn parked(cx: &TestAppContext, panel: &Entity<DevicePanel>) -> Option<bool> {
    let pool = pool(cx, panel);
    assert!(pool.len() <= 1, "one session: {pool:?}");
    pool.first().map(|(_, parked)| *parked)
}

#[gpui_kit::test]
fn hiding_parks_the_session_and_showing_within_five_minutes_resumes_it(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = parkable_vm(cx, &rt, true);
    // A Copy waits for the guest as the viewer hides.
    cx.simulate_keystrokes(window, "cmd-c");
    key_up(cx, window, "cmd-c");
    assert_eq!(
        sent(cx, &panel),
        [
            command_key("c", KeyPhase::Down),
            command_key("c", KeyPhase::Up)
        ]
    );
    show(cx, &panel, false);
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::ReleaseAll, ScreenClientMessage::Pause],
        "release_all goes before pause"
    );
    assert_eq!(parked(cx, &panel), Some(true), "the socket stays open");
    cx.read(|cx| {
        let p = panel.read(cx);
        assert!(p.vm_session().copy_delay.is_none() && p.vm_session().copy_pending.is_none());
        assert_eq!(p.vm_epoch(), None, "nothing goes to a parked screen");
    });
    advance(cx, 300);
    assert!(
        sent(cx, &panel).is_empty(),
        "the cancelled Copy asks for nothing"
    );

    advance(cx, 4 * 60_000);
    show(cx, &panel, true);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::Resume]);
    assert_eq!(parked(cx, &panel), Some(false));
    cx.read(|cx| {
        let p = panel.read(cx);
        assert_eq!(
            p.vm_session().stream.as_ref().map(|s| s.generation()),
            Some(1)
        );
        assert_eq!(
            p.vm_epoch(),
            None,
            "input waits for a frame relayed after the resume"
        );
    });
    cx.simulate_keystrokes(window, "cmd-c");
    assert!(sent(cx, &panel).is_empty(), "no input before that frame");
    // Delivered is not enough: input follows a paint of the current resume.
    let painted = |cx: &mut TestAppContext, generation| {
        cx.update(|cx| panel.update(cx, |p, cx| p.vm_shown_painted(generation, cx)));
        cx.read(|cx| panel.read(cx).vm_epoch())
    };
    assert_eq!(painted(cx, 0), None, "the picture from before the park");
    assert_eq!(painted(cx, 1), Some(1), "a frame relayed after the resume");

    // A second park: the first one's timer no longer counts.
    show(cx, &panel, false);
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::ReleaseAll, ScreenClientMessage::Pause]
    );
    advance(cx, 2 * 60_000);
    assert_eq!(
        parked(cx, &panel),
        Some(true),
        "the resume cancelled the first park's expiry"
    );
    advance(cx, 3 * 60_000 + 1_000);
    assert_eq!(parked(cx, &panel), None, "five minutes parked disconnect");
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::ReleaseAll],
        "a clean close"
    );
    cx.read(|cx| {
        let p = panel.read(cx);
        assert!(p.vm.selected_key().is_some(), "the thread keeps its screen");
        assert_eq!(p.vm_session().status, VmStatus::Connecting(None));
    });
    show(cx, &panel, true);
    assert!(
        cx.read(|cx| panel
            .read(cx)
            .vm_session()
            .stream
            .as_ref()
            .is_some_and(|s| !s.is_parked() && s.generation() == 0)),
        "showing it again connects afresh"
    );
}

#[gpui_kit::test]
fn an_older_helper_gets_no_pause_and_resumes_from_a_keyframe(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (_window, panel) = parkable_vm(cx, &rt, false);
    show(cx, &panel, false);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    assert_eq!(parked(cx, &panel), Some(true), "Conn parks it all the same");
    show(cx, &panel, true);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::RequestKeyframe]);
    assert_eq!(parked(cx, &panel), Some(false));
}

#[gpui_kit::test]
fn each_thread_remembers_its_own_screen(cx: &mut TestAppContext) {
    use conn_state::PanelOwner;
    let rt = idle_runtime();
    let (window, panel) = mount_wide(cx, 420.0);
    let owner = |environment: &str, thread: &str| Some(PanelOwner::new(environment, thread));
    let set_owner = |cx: &mut TestAppContext, owner: Option<PanelOwner>| {
        view(cx, &panel, owner, true, true);
    };
    let selected = |cx: &TestAppContext| cx.read(|cx| panel.read(cx).vm.selected_key().cloned());
    let running = |key: &str, parked: bool| (key.to_owned(), parked);
    let one = || Some("1".to_owned());
    set_owner(cx, owner("env-a", "t1"));
    open_vm(cx, window, &panel, vm_candidate(&rt));
    vm_event(cx, &panel, VmEvent::Hello(vm_hello(true)));
    let _ = sent(cx, &panel);

    set_owner(cx, owner("env-a", "t2"));
    assert_eq!(selected(cx), None, "another thread shows the list");
    assert_eq!(pool(cx, &panel), [running("1", true)], "the session parks");
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::ReleaseAll, ScreenClientMessage::Pause]
    );
    set_owner(cx, owner("env-b", "t1"));
    assert_eq!(
        selected(cx),
        None,
        "the same thread id on another environment has its own screen"
    );
    set_owner(cx, owner("env-a", "t1"));
    assert_eq!(selected(cx), one(), "back on its thread");
    assert_eq!(pool(cx, &panel), [running("1", false)], "resumed");
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::Resume]);

    // Thread two opens another VM: the parked session stays for thread one.
    set_owner(cx, owner("env-a", "t2"));
    let _ = sent(cx, &panel);
    let mut other = vm_candidate(&rt);
    other.instance_id = 2;
    open_vm(cx, window, &panel, other);
    assert!(sent(cx, &panel).is_empty(), "the first VM's park goes on");
    assert_eq!(selected(cx), Some("2".to_owned()));
    assert_eq!(pool(cx, &panel), [running("1", true), running("2", false)]);
    as_connected(cx, &panel, true);
    set_owner(cx, owner("env-a", "t1"));
    assert_eq!(selected(cx), one());
    assert_eq!(
        pool(cx, &panel),
        [running("1", false), running("2", true)],
        "thread one resumes its own VM and thread two's parks"
    );

    // Disconnect forgets only thread one's screen and closes only its VM.
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    assert_eq!(selected(cx), None);
    assert_eq!(pool(cx, &panel), [running("2", true)]);
    set_owner(cx, owner("env-a", "t2"));
    assert_eq!(selected(cx), Some("2".to_owned()));
    assert_eq!(pool(cx, &panel), [running("2", false)]);
    set_owner(cx, owner("env-a", "t1"));
    assert_eq!(selected(cx), None);
}

#[gpui_kit::test]
fn a_parked_session_ends_cleanly_when_it_closes_or_its_target_leaves(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = parkable_vm(cx, &rt, true);
    show(cx, &panel, false);
    let _ = sent(cx, &panel);
    // The Hub no longer lists the VM while the viewer is hidden.
    let mut other = vm_candidate(&rt);
    other.instance_id = 2;
    cx.update(|cx| panel.update(cx, |p, cx| p.set_screen_candidates(vec![other], cx)));
    assert_eq!(parked(cx, &panel), None);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);

    // The socket closes while parked (taken over, revoked, a network drop): the session ends
    // with `Disconnected`, and showing the screen again does not take it back.
    open_vm(cx, window, &panel, vm_candidate(&rt));
    vm_event(cx, &panel, VmEvent::Hello(vm_hello(true)));
    show(cx, &panel, false);
    let closed = VmStatus::Disconnected(super::vm_stream::PARKED_CLOSE.to_owned());
    vm_event(cx, &panel, VmEvent::Status(closed.clone()));
    assert_eq!(parked(cx, &panel), None);
    show(cx, &panel, true);
    assert_eq!(parked(cx, &panel), None, "no reconnect");
    assert_eq!(
        cx.read(|cx| panel.read(cx).vm_session().status.clone()),
        closed
    );
    assert!(labels(cx, window).iter().any(|label| label == "Reconnect"));
}

#[gpui_kit::test]
fn hiding_still_tears_down_a_simulator_stream_while_the_mac_screen_parks(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (_window, panel) = parkable_vm(cx, &rt, true);
    open_simulator(cx, &panel);
    assert!(
        cx.read(|cx| panel.read(cx).desired_stream_target().is_some()),
        "the simulator streams while shown"
    );
    show(cx, &panel, false);
    cx.read(|cx| {
        let p = panel.read(cx);
        assert!(p.desired_stream_target().is_none() && p.stream_session.is_none());
    });
    assert_eq!(parked(cx, &panel), Some(true), "only the Mac screen parks");
}

/// Gives the panel's newest session the state of a connected socket: a `config`, a painted
/// frame of it and a `hello` reporting `pause`, recording what it sends.
fn as_connected(cx: &mut TestAppContext, panel: &Entity<DevicePanel>, pause: bool) {
    cx.update(|cx| {
        panel.update(cx, |p, _| {
            let sent = p.vm.sent.clone();
            p.vm_session_mut().stream.as_mut().expect("a session").sent = Some(sent);
            p.vm_session_mut().status = VmStatus::Connected;
            p.vm_session_mut().config = Some(super::vm_stream::VmConfig {
                epoch: 1,
                logical_width: 1440,
                logical_height: 900,
                encoded_width: 1440,
                encoded_height: 900,
                mode: None,
                codec: conn_client::screen::ScreenCodec::H264,
            });
            p.vm_session_mut().frame_epoch = Some(1);
            p.vm_session_mut().hello = Some(vm_hello(pause));
            p.vm_session_mut().configured = true;
        })
    });
    let _ = sent(cx, panel);
}

/// The shell hands over the next thread and a hidden Device tab in one step: the shown
/// thread's session parks, and nothing connects to the target the next thread remembers.
#[gpui_kit::test]
fn switching_to_a_thread_with_device_hidden_parks_without_connecting_its_target(
    cx: &mut TestAppContext,
) {
    use conn_state::PanelOwner;
    let rt = idle_runtime();
    let (window, panel) = mount_wide(cx, 420.0);
    let a = Some(PanelOwner::new("env-a", "thread-a"));
    let b = Some(PanelOwner::new("env-a", "thread-b"));
    // Thread B remembers VM 2, thread A shows VM 1.
    view(cx, &panel, b.clone(), true, true);
    let mut other = vm_candidate(&rt);
    other.instance_id = 2;
    open_vm(cx, window, &panel, other);
    view(cx, &panel, a, true, true);
    open_vm(cx, window, &panel, vm_candidate(&rt));
    as_connected(cx, &panel, true);
    assert_eq!(pool(cx, &panel), [("1".to_owned(), false)]);

    view(cx, &panel, b, false, true);
    assert_eq!(
        pool(cx, &panel),
        [("1".to_owned(), true)],
        "thread A's session parks; none starts for thread B's VM"
    );
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::ReleaseAll, ScreenClientMessage::Pause]
    );
    assert_eq!(
        cx.read(|cx| panel.read(cx).vm.selected_key().cloned()),
        Some("2".to_owned()),
        "thread B still remembers its VM"
    );
}

/// A target taken over while parked stays disconnected until Reconnect, however many other
/// targets were shown in between.
#[gpui_kit::test]
fn a_parked_takeover_waits_for_reconnect_across_other_targets(cx: &mut TestAppContext) {
    use conn_state::PanelOwner;
    let rt = idle_runtime();
    let (window, panel) = mount_wide(cx, 420.0);
    let a = Some(PanelOwner::new("env-a", "thread-a"));
    let b = Some(PanelOwner::new("env-a", "thread-b"));
    view(cx, &panel, a.clone(), true, true);
    open_vm(cx, window, &panel, vm_candidate(&rt));
    as_connected(cx, &panel, true);
    view(cx, &panel, b, true, true);
    let taken = VmStatus::Disconnected("taken over by another viewer".to_owned());
    vm_event(cx, &panel, VmEvent::Status(taken.clone()));
    let mut other = vm_candidate(&rt);
    other.instance_id = 2;
    open_vm(cx, window, &panel, other);
    assert_eq!(pool(cx, &panel), [("2".to_owned(), false)]);

    view(cx, &panel, a, true, true);
    assert!(pool(cx, &panel).is_empty(), "VM 1 is not taken back");
    assert_eq!(
        cx.read(|cx| panel.read(cx).vm_session().status.clone()),
        taken
    );
    cx.update_window(window, |_, w, cx| w.click("vm-reconnect", cx))
        .expect("window");
    assert_eq!(
        pool(cx, &panel),
        [("1".to_owned(), false)],
        "Reconnect connects again"
    );
}

/// An overlay over the panel stops a simulator stream, as before, while the Mac screen keeps
/// streaming under it.
#[gpui_kit::test]
fn an_overlay_stops_the_simulator_stream_but_not_the_mac_screen(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (_window, panel) = parkable_vm(cx, &rt, true);
    open_simulator(cx, &panel);
    let simulator =
        |cx: &TestAppContext| cx.read(|cx| panel.read(cx).desired_stream_target().is_some());
    assert!(simulator(cx));
    view(cx, &panel, None, true, false);
    assert!(!simulator(cx), "the overlay stops the simulator stream");
    assert_eq!(
        parked(cx, &panel),
        Some(false),
        "the Mac screen keeps streaming"
    );
    assert!(sent(cx, &panel).is_empty(), "nothing pauses it");
    view(cx, &panel, None, true, true);
    assert!(simulator(cx), "uncovered, the simulator streams again");
}

#[gpui_kit::test]
fn resuming_a_helper_without_screen_recording_asks_for_no_keyframe(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (_window, panel) = live_vm(cx, &rt);
    vm_event(cx, &panel, VmEvent::Hello(vm_hello_capturing(false, false)));
    let _ = sent(cx, &panel);
    show(cx, &panel, false);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    show(cx, &panel, true);
    assert!(sent(cx, &panel).is_empty(), "no video will come to recover");
    assert_eq!(parked(cx, &panel), Some(false));
}

/// A reconnect while shown: the new helper starts at epoch 1 again, as the old one did. Neither
/// the old picture, which is dropped, nor a repaint of it lets input go to the new desktop;
/// only a painted frame of the new socket does.
#[gpui_kit::test]
fn after_a_reconnect_only_a_painted_frame_of_the_new_socket_lets_input_through(
    cx: &mut TestAppContext,
) {
    let rt = idle_runtime();
    let (_window, panel) = parkable_vm(cx, &rt, true);
    let epoch = |cx: &TestAppContext| cx.read(|cx| panel.read(cx).vm_epoch());
    let painted = |cx: &mut TestAppContext, generation| {
        cx.update(|cx| panel.update(cx, |p, cx| p.vm_shown_painted(generation, cx)));
    };
    painted(cx, 0);
    assert_eq!(epoch(cx), Some(1), "the first socket's frame is on screen");

    // The network drops; the session opens its next socket.
    cx.update(|cx| {
        panel.update(cx, |p, _| {
            p.vm_session()
                .stream
                .as_ref()
                .expect("session")
                .new_socket_for_test();
        })
    });
    vm_event(
        cx,
        &panel,
        VmEvent::Status(VmStatus::Connecting(Some("reconnecting".to_owned()))),
    );
    assert!(
        cx.read(|cx| panel.read(cx).vm_session().frame.is_none()),
        "the old picture goes"
    );
    vm_event(cx, &panel, VmEvent::Hello(vm_hello(true)));
    vm_event(cx, &panel, VmEvent::Status(VmStatus::Connected));
    vm_event(
        cx,
        &panel,
        VmEvent::Config(super::vm_stream::VmConfig {
            epoch: 1,
            logical_width: 1440,
            logical_height: 900,
            encoded_width: 1440,
            encoded_height: 900,
            mode: None,
            codec: conn_client::screen::ScreenCodec::H264,
        }),
    );
    // A redraw of the old socket's image, at the same epoch and generation as before.
    painted(cx, 0);
    assert_eq!(epoch(cx), None, "no input on a desktop not yet shown");
    painted(cx, 1);
    assert_eq!(epoch(cx), Some(1), "the new socket's frame is on screen");
}

/// A Mac's picture and the surface around it end at the card's bottom corners, which GPUI cannot
/// clip a video to. What a point on it means does not change.
#[cfg(target_os = "macos")]
#[test]
fn a_mac_screen_follows_the_cards_corners_and_keeps_its_points() {
    use conn_ui::chrome::{BAR_HEIGHT_PX, CardClip};
    use gpui_kit::{Corners, point};

    let rt = idle_runtime();
    let mut ctx = gpui_kit::HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(conn_assets::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    // A 16 by 16 blue picture: the first viewport is square, so the picture fills it.
    for (width, height, fills) in [
        (400.0, 400.0 + BAR_HEIGHT_PX, true),
        (433.3, 433.3 + BAR_HEIGHT_PX, true),
        (600.0, 400.0 + BAR_HEIGHT_PX, false),
    ] {
        let candidate = vm_candidate(&rt);
        let (window, panel) = ctx.update(|cx| {
            gpui_kit::init(cx);
            let theme = conn_theme::theme_by_id("dark-ocean").expect("built-in theme");
            let tokens = Tokens::derive(&theme);
            apply_kit_theme(&tokens, cx);
            let bounds = Bounds::new(Point::default(), size(px(width), px(height)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                focus: false,
                show: false,
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                let clip = CardClip::default();
                clip.set(
                    Bounds::new(Point::default(), window.viewport_size()),
                    Corners::all(px(13.5)),
                );
                cx.new(|cx| DevicePanel::new(tokens, clip, window, cx))
            })
            .expect("window opens")
        });
        ctx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.set_visible(true, cx);
                let target = super::vm_stream::ScreenTarget::from(candidate);
                let key = target.key();
                p.vm.sessions
                    .insert(key.clone(), RemoteControlSession::new(target));
                p.vm.select_for_test(key.clone());
                p.vm.shown = Some(key);
                let slot = super::vm_stream::VmFrameSlot::default();
                slot.store(
                    (1, 0),
                    blue_picture(),
                    std::time::Duration::ZERO,
                    &Default::default(),
                );
                let session = p.vm_session_mut();
                session.config = Some(super::vm_stream::VmConfig {
                    epoch: 1,
                    logical_width: 16,
                    logical_height: 16,
                    encoded_width: 16,
                    encoded_height: 16,
                    mode: None,
                    codec: conn_client::screen::ScreenCodec::H264,
                });
                session.frame = slot.take();
                session.frame_epoch = Some(1);
                cx.notify();
            });
        });
        let scale = ctx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.render_frame(cx);
                window.scale_factor()
            })
            .expect("window");
        let image = ctx.capture_screenshot(window).expect("a screenshot");
        // `inset` points from both sides of a bottom corner.
        let corner = |right: bool, inset: f32| {
            let x = if right { width - inset } else { inset };
            *image.get_pixel((x * scale) as u32, ((height - inset) * scale) as u32)
        };
        let is_blue = |pixel: image::Rgba<u8>| pixel.0[2] > 200 && pixel.0[0] < 40;
        // The bar has no fill of its own: this is what lies under the panel.
        let under = *image.get_pixel(1, 1);
        for right in [false, true] {
            for inset in [1.0, 2.5] {
                assert_eq!(corner(right, inset), under, "{width} at {inset}");
            }
            assert_ne!(corner(right, 5.5), under, "{width}: inside the curve");
            assert_eq!(is_blue(corner(right, 5.5)), fills, "{width}");
        }
        let middle = point(px(width / 2.0), px((height + BAR_HEIGHT_PX) / 2.0));
        assert!(is_blue(*image.get_pixel(
            (f32::from(middle.x) * scale) as u32,
            (f32::from(middle.y) * scale) as u32
        )));
        ctx.update(|cx| {
            let panel = panel.read(cx);
            let (x, y) = panel.vm_point(middle, false).expect("on the picture");
            assert!((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01, "{x} {y}");
            let start = point(
                px((width - (height - BAR_HEIGHT_PX)) / 2.0),
                px(BAR_HEIGHT_PX),
            );
            let (x, y) = panel.vm_point(start, true).expect("clamped");
            assert!(x.abs() < 0.01 && y.abs() < 0.01, "{x} {y}");
        });
    }
}

/// One decoded 16 by 16 frame of blue (`conn-video`'s own test stream).
#[cfg(target_os = "macos")]
fn blue_picture() -> conn_video::SurfaceFrame {
    let sps = vec![
        0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x1e, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00,
        0x03, 0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20,
    ];
    let pps = vec![0x68, 0xcb, 0x83, 0xcb, 0x20];
    let picture = [
        0, 0, 0, 19, 0x65, 0x88, 0x84, 0x0a, 0xf1, 0x18, 0xa0, 0x00, 0x27, 0xa7, 0x1c, 0x00, 0x04,
        0xbe, 0x23, 0x80, 0x00, 0x82, 0xee,
    ];
    conn_video::VideoToolboxDecoder::new_surface(&[sps], &[pps])
        .expect("a decoder")
        .decode_avcc_surface(&picture)
        .expect("a valid picture")
        .expect("a decoded frame")
}
