//! Full keyboard capture on the Mac screen view: the panel's side, with a tap that never
//! starts, fed the outputs a real one would hand over.

use conn_client::screen::{
    KeyPhase, MomentumPhase, MouseButton as ScreenButton, PointerKind, RawKeyPhase,
    ScreenClientMessage, ScreenCodec, ScreenTccStatus, ScrollPhase, mods,
};
use conn_video::event_tap::{
    ACCESSIBILITY_SETTINGS_URL, INPUT_MONITORING_SETTINGS_URL, SpaceDirection, TapKeyPhase,
    TapModifiers, TapOutput, TapPermission, TapPoint, TapRect, TapScroll, keycode,
};
use gpui_kit::AppContext as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, Entity, Modifiers, MouseButton, NavigationDirection, Point, TestAppContext,
    VisualTestContext, px,
};

use super::super::DevicePanel;
use super::super::vm_capture::PERMISSION_LABEL;
use super::super::vm_stream::{VmConfig, VmEvent, VmHello, VmStatus};
use super::{advance, blur, idle_runtime, labels, live_vm, sent, vm_event};

const GRANTED: TapPermission = TapPermission {
    accessibility: true,
    input_monitoring: true,
};

/// Where the tests place the viewport on screen.
const SCREEN_ORIGIN: (f64, f64) = (1000.0, 500.0);

fn hello(raw_input: bool, control_granted: bool) -> VmHello {
    VmHello {
        tcc: ScreenTccStatus {
            screen_capture: true,
            accessibility: true,
            post_events: true,
        },
        control_granted,
        screen_locked: false,
        secure_input: false,
        raw_input,
    }
}

fn update(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
    f: impl FnOnce(&mut DevicePanel, &mut gpui_kit::Window, &mut gpui_kit::Context<'_, DevicePanel>),
) {
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |p, cx| f(p, window, cx));
    })
    .expect("window");
}

fn capture_on(cx: &TestAppContext, panel: &Entity<DevicePanel>) -> bool {
    cx.read(|cx| panel.read(cx).vm.capture.on)
}

/// Re-reads permission as Commander becoming active does.
fn reactivate(cx: &mut TestAppContext, window: AnyWindowHandle, panel: &Entity<DevicePanel>) {
    update(cx, window, panel, |p, window, _| p.vm_track_focus(window));
}

/// A connected VM view with `raw_input`, control and both grants: capture runs.
fn capturing(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
) -> (AnyWindowHandle, Entity<DevicePanel>) {
    let (window, panel) = live_vm(cx, rt);
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = GRANTED;
        p.vm.capture
            .viewport_on_screen
            .set(p.vm.viewport.get().map(|v| TapRect {
                x: SCREEN_ORIGIN.0,
                y: SCREEN_ORIGIN.1,
                width: f64::from(f32::from(v.size.width)),
                height: f64::from(f32::from(v.size.height)),
            }));
    });
    reactivate(cx, window, &panel);
    vm_event(cx, &panel, VmEvent::Hello(hello(true, true)));
    assert!(capture_on(cx, &panel), "every condition holds");
    sent(cx, &panel);
    (window, panel)
}

fn output(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
    output: TapOutput,
) {
    update(cx, window, panel, |p, window, cx| {
        p.vm_tap_output(output, window, cx);
    });
}

fn held(command: bool) -> TapModifiers {
    TapModifiers {
        command,
        ..TapModifiers::default()
    }
}

fn key(phase: TapKeyPhase, keycode: u16, mods: TapModifiers) -> TapOutput {
    TapOutput::Key {
        phase,
        keycode,
        mods,
        repeat: false,
    }
}

fn raw(phase: RawKeyPhase, keycode: u16, mods: u32) -> ScreenClientMessage {
    ScreenClientMessage::RawKey {
        epoch: 1,
        phase,
        keycode,
        mods,
    }
}

fn viewport_center(cx: &TestAppContext, panel: &Entity<DevicePanel>) -> Point<gpui_kit::Pixels> {
    cx.read(|cx| panel.read(cx).vm.viewport.get())
        .expect("viewport laid out")
        .center()
}

#[gpui_kit::test]
fn vm_capture_turns_on_only_while_every_condition_holds(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    assert!(!capture_on(cx, &panel), "no raw_input yet");
    vm_event(cx, &panel, VmEvent::Hello(hello(true, true)));
    assert!(!capture_on(cx, &panel), "no Accessibility");
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = TapPermission {
            accessibility: false,
            input_monitoring: true,
        };
    });
    reactivate(cx, window, &panel);
    assert!(!capture_on(cx, &panel), "still no Accessibility");
    // A grant made in System Settings shows once Commander is active again.
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = GRANTED
    });
    reactivate(cx, window, &panel);
    assert!(capture_on(cx, &panel), "granted while away");
    assert!(cx.read(|cx| panel.read(cx).vm.capture.fake.enabled));
    sent(cx, &panel);

    // Each condition that goes away turns capture off and releases everything once.
    let exits: [(&str, VmEvent, VmEvent); 3] = [
        (
            "TCC required",
            VmEvent::Status(VmStatus::TccRequired("grant".into())),
            VmEvent::Status(VmStatus::Connected),
        ),
        (
            "no raw input",
            VmEvent::Hello(hello(false, true)),
            VmEvent::Hello(hello(true, true)),
        ),
        (
            "the socket reconnects",
            VmEvent::Status(VmStatus::Connecting(None)),
            VmEvent::Status(VmStatus::Connected),
        ),
    ];
    for (why, leave, back) in exits {
        vm_event(cx, &panel, leave);
        assert!(!capture_on(cx, &panel), "{why}: off");
        assert!(
            !cx.read(|cx| panel.read(cx).vm.capture.fake.enabled),
            "{why}"
        );
        assert!(
            sent(cx, &panel).contains(&ScreenClientMessage::ReleaseAll),
            "{why}: release_all"
        );
        vm_event(cx, &panel, back);
        if !capture_on(cx, &panel) {
            // A new socket waits for its config and a frame of it.
            update(cx, window, &panel, |p, _, _| {
                p.vm.config = Some(VmConfig {
                    epoch: 1,
                    logical_width: 1440,
                    logical_height: 900,
                    encoded_width: 1440,
                    encoded_height: 900,
                    mode: None,
                    codec: ScreenCodec::H264,
                });
                p.vm.frame_epoch = Some(1);
                p.vm_announce_focus();
            });
        }
        assert!(capture_on(cx, &panel), "{why}: back on");
        sent(cx, &panel);
    }

    // Without control the session takes no input: capture ends, and nothing more is sent.
    vm_event(cx, &panel, VmEvent::Hello(hello(true, false)));
    assert!(!capture_on(cx, &panel), "no control");
    assert!(!sent(cx, &panel).contains(&ScreenClientMessage::ReleaseAll));
    vm_event(cx, &panel, VmEvent::Hello(hello(true, true)));
    assert!(capture_on(cx, &panel), "control back");
    sent(cx, &panel);

    // It first starts only with a frame of the current epoch.
    blur(cx, window);
    assert!(!capture_on(cx, &panel), "blurred");
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll], "once");
    update(cx, window, &panel, |p, window, cx| {
        p.vm.frame_epoch = None;
        window.focus(&p.vm.focus, cx);
        p.vm_track_focus(window);
    });
    assert!(!capture_on(cx, &panel), "no frame of the epoch yet");
    update(cx, window, &panel, |p, _, _| {
        p.vm.frame_epoch = Some(1);
        p.vm_announce_focus();
    });
    assert!(capture_on(cx, &panel), "the frame shows");

    VisualTestContext::from_window(window, cx).deactivate_window();
    assert!(!capture_on(cx, &panel), "the app or window went inactive");
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    cx.update_window(window, |_, w, _| w.activate_window())
        .expect("window");
    cx.run_until_parked();
    reactivate(cx, window, &panel);
    assert!(capture_on(cx, &panel), "active again");
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(false, cx)));
    assert!(!capture_on(cx, &panel), "hidden");
}

#[gpui_kit::test]
fn vm_capture_a_refused_tap_keeps_todays_input_and_says_why(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    let reason = "macOS refused full keyboard capture, so system shortcuts stay on this Mac.";
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.refuse = Some(reason.to_owned());
        p.vm.capture.fake.os_permission = GRANTED;
    });
    reactivate(cx, window, &panel);
    vm_event(cx, &panel, VmEvent::Hello(hello(true, true)));
    assert!(!capture_on(cx, &panel));
    assert!(
        labels(cx, window).iter().any(|l| l == reason),
        "the note says why"
    );
    sent(cx, &panel);
    cx.simulate_keystrokes(window, "cmd-w");
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::Key {
            epoch: 1,
            phase: KeyPhase::Down,
            key: "w".into(),
            mods: mods::COMMAND,
        }],
        "today's path"
    );
    // No other tap location is tried; a new click tries the same one again.
    VisualTestContext::from_window(window, cx).simulate_mouse_down(
        viewport_center(cx, &panel),
        MouseButton::Left,
        Modifiers::default(),
    );
    assert!(!capture_on(cx, &panel));
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.refuse = None
    });
    VisualTestContext::from_window(window, cx).simulate_mouse_down(
        viewport_center(cx, &panel),
        MouseButton::Left,
        Modifiers::default(),
    );
    assert!(capture_on(cx, &panel), "allowed now");
    assert!(
        !labels(cx, window).iter().any(|l| l == reason),
        "the note is gone"
    );
    assert_eq!(cx.read(|cx| panel.read(cx).vm.capture.fake.starts), 1);
}

#[gpui_kit::test]
fn vm_capture_sends_cmd_space_cmd_tab_and_lone_modifiers_as_raw_keys(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    for out in [
        key(TapKeyPhase::Down, keycode::COMMAND, held(true)),
        key(TapKeyPhase::Down, keycode::SPACE, held(true)),
        key(TapKeyPhase::Up, keycode::SPACE, held(true)),
        key(TapKeyPhase::Down, keycode::TAB, held(true)),
        key(TapKeyPhase::Up, keycode::TAB, held(true)),
        key(TapKeyPhase::Up, keycode::COMMAND, held(false)),
        key(
            TapKeyPhase::Flags,
            keycode::CAPS_LOCK,
            TapModifiers {
                caps_lock: true,
                ..TapModifiers::default()
            },
        ),
    ] {
        output(cx, window, &panel, out);
    }
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::COMMAND, mods::COMMAND),
            raw(RawKeyPhase::Down, keycode::SPACE, mods::COMMAND),
            raw(RawKeyPhase::Up, keycode::SPACE, mods::COMMAND),
            raw(RawKeyPhase::Down, keycode::TAB, mods::COMMAND),
            raw(RawKeyPhase::Up, keycode::TAB, mods::COMMAND),
            raw(RawKeyPhase::Up, keycode::COMMAND, 0),
            raw(RawKeyPhase::Flags, keycode::CAPS_LOCK, mods::CAPS_LOCK),
        ]
    );
    // A repeat goes out only for a key the VM holds; an up only for a press it saw.
    output(
        cx,
        window,
        &panel,
        TapOutput::Key {
            phase: TapKeyPhase::Down,
            keycode: 0x00,
            mods: TapModifiers::default(),
            repeat: true,
        },
    );
    output(cx, window, &panel, key(TapKeyPhase::Up, 0x00, held(false)));
    assert!(sent(cx, &panel).is_empty());
}

#[gpui_kit::test]
fn vm_capture_a_display_change_forgets_held_keys_and_waits_for_its_frame(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Down, keycode::COMMAND, held(true)),
    );
    sent(cx, &panel);
    let forget_before = cx.read(|cx| panel.read(cx).vm.capture.control.read(&mut None).forget);
    vm_event(
        cx,
        &panel,
        VmEvent::Config(VmConfig {
            epoch: 2,
            logical_width: 1280,
            logical_height: 800,
            encoded_width: 2560,
            encoded_height: 1600,
            mode: None,
            codec: ScreenCodec::H264,
        }),
    );
    let inputs = cx.read(|cx| panel.read(cx).vm.capture.control.read(&mut None));
    assert!(capture_on(cx, &panel), "the tap stays on");
    assert!(inputs.blocked, "input waits for the new epoch's frame");
    assert_eq!(inputs.forget, forget_before + 1, "held keys are forgotten");
    output(cx, window, &panel, key(TapKeyPhase::Down, 0x0C, held(true)));
    assert!(
        sent(cx, &panel).is_empty(),
        "nothing goes out without an epoch"
    );
    update(cx, window, &panel, |p, _, _| {
        p.vm.frame_epoch = Some(2);
        p.vm_announce_focus();
    });
    assert!(!cx.read(|cx| panel.read(cx).vm.capture.control.read(&mut None).blocked));
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::COMMAND, held(false)),
    );
    assert!(
        sent(cx, &panel).is_empty(),
        "a forgotten key's release is not sent"
    );
}

#[gpui_kit::test]
fn vm_capture_events_other_apps_post_take_todays_path_once(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    // Dictation or a text expander: the tap passes it, GPUI sees it once.
    cx.simulate_keystrokes(window, "cmd-w");
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::Key {
            epoch: 1,
            phase: KeyPhase::Down,
            key: "w".into(),
            mods: mods::COMMAND,
        }]
    );
}

#[gpui_kit::test]
fn vm_capture_a_tap_macos_disabled_releases_and_returns_only_if_still_wanted(
    cx: &mut TestAppContext,
) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Down, 0x00, held(false)),
    );
    sent(cx, &panel);
    let enables = cx.read(|cx| panel.read(cx).vm.capture.fake.enables);
    output(cx, window, &panel, TapOutput::Disabled);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    assert!(capture_on(cx, &panel));
    assert_eq!(
        cx.read(|cx| panel.read(cx).vm.capture.fake.enables),
        enables + 1,
        "turned on again"
    );
    output(cx, window, &panel, key(TapKeyPhase::Up, 0x00, held(false)));
    assert!(sent(cx, &panel).is_empty(), "the held key was forgotten");
    // Accessibility revoked meanwhile: it stays off.
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.permission.accessibility = false;
    });
    output(cx, window, &panel, TapOutput::Disabled);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    assert!(!capture_on(cx, &panel));
    assert!(!cx.read(|cx| panel.read(cx).vm.capture.fake.enabled));
}

#[gpui_kit::test]
fn vm_capture_release_chord_blurs_and_only_a_click_captures_again(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    output(
        cx,
        window,
        &panel,
        key(
            TapKeyPhase::Down,
            keycode::CONTROL,
            TapModifiers {
                control: true,
                ..TapModifiers::default()
            },
        ),
    );
    sent(cx, &panel);
    output(cx, window, &panel, TapOutput::Released);
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| w.render_frame(cx))
        .expect("window");
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll], "once");
    assert!(!capture_on(cx, &panel));
    assert!(
        !cx.update_window(window, |_, w, cx| panel.read(cx).vm.focus.is_focused(w))
            .expect("window"),
        "the viewport is blurred"
    );
    // Late output of the ended capture does nothing.
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Down, keycode::ESCAPE, held(false)),
    );
    assert!(sent(cx, &panel).is_empty());
    // A late focus event does not capture again; a click does.
    update(cx, window, &panel, |p, window, cx| {
        window.focus(&p.vm.focus, cx);
        p.vm_track_focus(window);
    });
    assert!(!capture_on(cx, &panel), "focus alone");
    VisualTestContext::from_window(window, cx).simulate_mouse_down(
        viewport_center(cx, &panel),
        MouseButton::Left,
        Modifiers::default(),
    );
    assert!(capture_on(cx, &panel), "a click on the viewport");
}

#[gpui_kit::test]
fn vm_capture_a_click_outside_gives_the_keyboard_back(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    VisualTestContext::from_window(window, cx).simulate_mouse_down(
        Point {
            x: px(5.0),
            y: px(5.0),
        },
        MouseButton::Left,
        Modifiers::default(),
    );
    assert!(!capture_on(cx, &panel));
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    update(cx, window, &panel, |p, window, cx| {
        window.focus(&p.vm.focus, cx);
        p.vm_track_focus(window);
    });
    assert!(
        !capture_on(cx, &panel),
        "only a click on the viewport captures"
    );
}

fn paste_setup(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
) -> (AnyWindowHandle, Entity<DevicePanel>) {
    let (window, panel) = capturing(cx, rt);
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("host".into())));
    (window, panel)
}

/// Command, then V: the clipboard goes over and V waits.
fn press_paste(cx: &mut TestAppContext, window: AnyWindowHandle, panel: &Entity<DevicePanel>) {
    output(
        cx,
        window,
        panel,
        key(TapKeyPhase::Down, keycode::COMMAND, held(true)),
    );
    output(
        cx,
        window,
        panel,
        key(TapKeyPhase::Down, keycode::ANSI_V, held(true)),
    );
    output(
        cx,
        window,
        panel,
        TapOutput::Key {
            phase: TapKeyPhase::Down,
            keycode: keycode::ANSI_V,
            mods: held(true),
            repeat: true,
        },
    );
    assert_eq!(
        sent(cx, panel),
        [
            raw(RawKeyPhase::Down, keycode::COMMAND, mods::COMMAND),
            ScreenClientMessage::SetClipboard {
                text: "host".into()
            },
        ],
        "the physical V is held back"
    );
}

#[gpui_kit::test]
fn vm_capture_paste_goes_out_once_after_the_ack_even_with_command_up_early(
    cx: &mut TestAppContext,
) {
    let rt = idle_runtime();
    let (window, panel) = paste_setup(cx, &rt);
    press_paste(cx, window, &panel);
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::ANSI_V, held(true)),
    );
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::COMMAND, held(false)),
    );
    assert_eq!(
        sent(cx, &panel),
        [raw(RawKeyPhase::Up, keycode::COMMAND, 0)]
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::ANSI_V, mods::COMMAND),
            raw(RawKeyPhase::Up, keycode::ANSI_V, 0),
        ],
        "V carries Command, and its release lets go of it"
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert!(sent(cx, &panel).is_empty(), "a late ack does nothing");

    // V still held at the ack: its own release follows later.
    press_paste(cx, window, &panel);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(
        sent(cx, &panel),
        [raw(RawKeyPhase::Down, keycode::ANSI_V, mods::COMMAND)]
    );
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::ANSI_V, held(true)),
    );
    assert_eq!(
        sent(cx, &panel),
        [raw(RawKeyPhase::Up, keycode::ANSI_V, mods::COMMAND)]
    );
}

#[gpui_kit::test]
fn vm_capture_paste_is_dropped_by_timeout_epoch_change_release_and_focus_loss(
    cx: &mut TestAppContext,
) {
    let rt = idle_runtime();
    let (window, panel) = paste_setup(cx, &rt);
    let ack_does_nothing = |cx: &mut TestAppContext, why: &str| {
        vm_event(cx, &panel, VmEvent::ClipboardAck);
        output(
            cx,
            window,
            &panel,
            key(TapKeyPhase::Up, keycode::ANSI_V, held(true)),
        );
        assert!(
            !sent(cx, &panel).iter().any(|m| matches!(
                m,
                ScreenClientMessage::RawKey {
                    keycode: keycode::ANSI_V,
                    ..
                }
            )),
            "{why}: no V"
        );
    };

    press_paste(cx, window, &panel);
    advance(cx, 1501);
    assert!(
        labels(cx, window)
            .iter()
            .any(|l| l == "The VM did not confirm the clipboard; nothing pasted.")
    );
    ack_does_nothing(cx, "timeout");
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::COMMAND, held(false)),
    );
    sent(cx, &panel);

    press_paste(cx, window, &panel);
    vm_event(
        cx,
        &panel,
        VmEvent::Config(VmConfig {
            epoch: 2,
            logical_width: 1440,
            logical_height: 900,
            encoded_width: 1440,
            encoded_height: 900,
            mode: None,
            codec: ScreenCodec::H264,
        }),
    );
    update(cx, window, &panel, |p, _, _| {
        p.vm.frame_epoch = Some(2);
        p.vm_announce_focus();
    });
    ack_does_nothing(cx, "epoch change");
    sent(cx, &panel);
    // Back on epoch 1 for the rest.
    update(cx, window, &panel, |p, _, _| {
        if let Some(config) = p.vm.config.as_mut() {
            config.epoch = 1;
        }
        p.vm.frame_epoch = Some(1);
        p.vm_announce_focus();
    });

    press_paste(cx, window, &panel);
    output(cx, window, &panel, TapOutput::Released);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    ack_does_nothing(cx, "release chord");
    VisualTestContext::from_window(window, cx).simulate_mouse_down(
        viewport_center(cx, &panel),
        MouseButton::Left,
        Modifiers::default(),
    );
    assert!(capture_on(cx, &panel));
    sent(cx, &panel);

    press_paste(cx, window, &panel);
    blur(cx, window);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    ack_does_nothing(cx, "focus loss");
}

#[gpui_kit::test]
fn vm_capture_cmd_c_still_copies_back(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Down, keycode::COMMAND, held(true)),
    );
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Down, keycode::ANSI_C, held(true)),
    );
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::ANSI_C, held(true)),
    );
    advance(cx, 249);
    assert_eq!(sent(cx, &panel).len(), 3, "Command, C down, C up");
    advance(cx, 1);
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::GetClipboard]);
    vm_event(cx, &panel, VmEvent::Clipboard("guest".into()));
    assert_eq!(
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .as_deref(),
        Some("guest")
    );
}

#[gpui_kit::test]
fn vm_capture_clicks_carry_the_modifiers_capture_holds(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Down, keycode::COMMAND, held(true)),
    );
    sent(cx, &panel);
    // macOS never saw Command go down, so the click itself carries none.
    VisualTestContext::from_window(window, cx).simulate_mouse_down(
        viewport_center(cx, &panel),
        MouseButton::Left,
        Modifiers::default(),
    );
    assert!(
        matches!(
            sent(cx, &panel).as_slice(),
            [ScreenClientMessage::Pointer {
                kind: PointerKind::Down,
                mods: mods::COMMAND,
                ..
            }]
        ),
        "Cmd+click"
    );
}

fn scroll_at(dy: i64, phase: u8, momentum: u8) -> TapOutput {
    TapOutput::Scroll {
        location: TapPoint {
            x: SCREEN_ORIGIN.0 + 10.0,
            y: SCREEN_ORIGIN.1 + 10.0,
        },
        scroll: TapScroll {
            point_dx: 0,
            point_dy: dy,
            fixed_dx: 0.0,
            fixed_dy: dy as f64 + 0.25,
            continuous: true,
            phase,
            momentum,
        },
        mods: TapModifiers::default(),
    }
}

#[gpui_kit::test]
fn vm_capture_scroll_gestures_go_out_whole_and_never_twice(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    for out in [
        scroll_at(0, 128, 0),
        scroll_at(-4, 1, 0),
        scroll_at(0, 4, 0),
        scroll_at(-2, 0, 1),
        scroll_at(0, 0, 3),
    ] {
        output(cx, window, &panel, out);
    }
    let messages = sent(cx, &panel);
    assert_eq!(messages.len(), 5, "phase-only events go out too");
    let ScreenClientMessage::Pointer {
        kind,
        dy,
        fixed_dy,
        is_continuous,
        scroll_phase,
        momentum_phase,
        x,
        y,
        ..
    } = &messages[1]
    else {
        panic!("a scroll: {messages:?}");
    };
    assert_eq!(*kind, PointerKind::Scroll);
    assert_eq!(*dy, Some(-4.0));
    assert_eq!(*fixed_dy, Some(-3.75));
    assert_eq!(*is_continuous, Some(true));
    assert_eq!(*scroll_phase, Some(ScrollPhase::Began));
    assert_eq!(*momentum_phase, Some(MomentumPhase::None));
    assert!(
        (0.0..0.1).contains(x) && (0.0..0.1).contains(y),
        "near the top left"
    );
    assert!(matches!(
        &messages[0],
        ScreenClientMessage::Pointer {
            scroll_phase: Some(ScrollPhase::MayBegin),
            dy: Some(0.0),
            ..
        }
    ));
    assert!(matches!(
        &messages[4],
        ScreenClientMessage::Pointer {
            momentum_phase: Some(MomentumPhase::End),
            ..
        }
    ));
    // What GPUI still sees (a gesture this Mac owns, or one posted by another app) stays
    // local while capture runs.
    VisualTestContext::from_window(window, cx).simulate_event(gpui_kit::ScrollEvent {
        position: viewport_center(cx, &panel),
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(-12.0))),
        ..Default::default()
    });
    assert!(sent(cx, &panel).is_empty(), "no double scroll");
}

#[gpui_kit::test]
fn vm_capture_buttons_four_and_five_need_raw_input(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    let click = |cx: &mut TestAppContext, direction| {
        let at = viewport_center(cx, &panel);
        let mut vcx = VisualTestContext::from_window(window, cx);
        vcx.simulate_mouse_down(at, MouseButton::Navigate(direction), Modifiers::default());
        vcx.simulate_mouse_up(at, MouseButton::Navigate(direction), Modifiers::default());
        sent(cx, &panel)
            .into_iter()
            .filter_map(|m| match m {
                ScreenClientMessage::Pointer { kind, button, .. } => Some((kind, button)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(
        click(cx, NavigationDirection::Back).is_empty(),
        "no raw_input"
    );
    vm_event(cx, &panel, VmEvent::Hello(hello(true, true)));
    sent(cx, &panel);
    assert_eq!(
        click(cx, NavigationDirection::Back),
        [
            (PointerKind::Down, Some(ScreenButton::Back)),
            (PointerKind::Up, Some(ScreenButton::Back)),
        ]
    );
    assert_eq!(
        click(cx, NavigationDirection::Forward),
        [
            (PointerKind::Down, Some(ScreenButton::Forward)),
            (PointerKind::Up, Some(ScreenButton::Forward)),
        ]
    );
}

#[gpui_kit::test]
fn vm_capture_a_completed_spaces_swipe_is_one_ctrl_arrow(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    for (direction, arrow) in [
        (SpaceDirection::Right, keycode::RIGHT_ARROW),
        (SpaceDirection::Left, keycode::LEFT_ARROW),
    ] {
        output(
            cx,
            window,
            &panel,
            TapOutput::SwitchSpace {
                direction,
                mods: TapModifiers::default(),
            },
        );
        assert_eq!(
            sent(cx, &panel),
            [
                raw(RawKeyPhase::Down, arrow, mods::CONTROL),
                raw(RawKeyPhase::Up, arrow, 0),
            ]
        );
    }
}

#[gpui_kit::test]
fn vm_capture_the_toolbar_offers_the_settings_page_only_while_permission_is_missing(
    cx: &mut TestAppContext,
) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    let shown = |cx: &mut TestAppContext| labels(cx, window).iter().any(|l| l == PERMISSION_LABEL);
    assert!(!shown(cx), "no raw_input: no button");
    // Without raw_input nothing new goes out: keys, text and scrolls take today's path.
    cx.simulate_keystrokes(window, "cmd-t");
    VisualTestContext::from_window(window, cx).simulate_event(gpui_kit::ScrollEvent {
        position: viewport_center(cx, &panel),
        delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(-12.0))),
        ..Default::default()
    });
    for message in sent(cx, &panel) {
        assert!(
            !matches!(message, ScreenClientMessage::RawKey { .. })
                && !matches!(
                    message,
                    ScreenClientMessage::Pointer {
                        scroll_phase: Some(_),
                        ..
                    } | ScreenClientMessage::Pointer {
                        fixed_dy: Some(_),
                        ..
                    }
                ),
            "{message:?}"
        );
    }

    vm_event(cx, &panel, VmEvent::Hello(hello(true, true)));
    assert!(shown(cx), "raw_input without Accessibility");
    cx.update_window(window, |_, w, cx| w.click("vm-keyboard-access", cx))
        .expect("window");
    cx.update_window(window, |_, w, cx| w.click("vm-keyboard-access", cx))
        .expect("window");
    let fake = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let fake = &panel.read(cx).vm.capture.fake;
            (fake.prompts, fake.opened.clone())
        })
    };
    assert_eq!(
        fake(cx),
        (
            1,
            vec![ACCESSIBILITY_SETTINGS_URL, ACCESSIBILITY_SETTINGS_URL]
        ),
        "the first click also asks, so Commander is listed"
    );

    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = TapPermission {
            accessibility: true,
            input_monitoring: false,
        };
    });
    reactivate(cx, window, &panel);
    assert!(shown(cx), "Input Monitoring refused");
    assert!(capture_on(cx, &panel), "the tap exists without it");
    cx.update_window(window, |_, w, cx| w.click("vm-keyboard-access", cx))
        .expect("window");
    assert_eq!(fake(cx).1.last(), Some(&INPUT_MONITORING_SETTINGS_URL));

    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = GRANTED
    });
    reactivate(cx, window, &panel);
    assert!(!shown(cx), "granted");
}
