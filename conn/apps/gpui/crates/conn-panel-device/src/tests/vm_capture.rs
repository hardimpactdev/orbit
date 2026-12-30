//! Full keyboard capture on the Mac screen view: the panel's side, with a tap that never
//! starts, fed the outputs a real one would hand over.

use conn_client::screen::{
    KeyPhase, MomentumPhase, MouseButton as ScreenButton, PointerKind, RawKeyPhase,
    ScreenClientMessage, ScreenCodec, ScreenTccStatus, ScrollPhase, mods,
};
use conn_video::event_tap::{
    ACCESSIBILITY_SETTINGS_URL, INPUT_MONITORING_SETTINGS_URL, SpaceDirection, TapCore, TapEvent,
    TapEventKind, TapKeyPhase, TapModifiers, TapOutput, TapPermission, TapPoint, TapRect,
    TapScroll, Verdict, keycode,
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
use super::{HostShortcut, advance, blur, idle_runtime, key_up, labels, live_vm, sent, vm_event};

const GRANTED: TapPermission = TapPermission {
    accessibility: true,
    input_monitoring: true,
};

/// Where the tests place the viewport on screen.
const SCREEN_ORIGIN: (f64, f64) = (1000.0, 500.0);

fn hello(raw_input: bool) -> VmHello {
    VmHello {
        tcc: ScreenTccStatus {
            screen_capture: true,
            accessibility: true,
            post_events: true,
        },
        screen_locked: false,
        secure_input: false,
        raw_input,
        pause: false,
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

/// Re-reads permission as Conn becoming active does.
fn reactivate(cx: &mut TestAppContext, window: AnyWindowHandle, panel: &Entity<DevicePanel>) {
    update(cx, window, panel, |p, window, _| p.vm_track_focus(window));
}

/// A connected VM view with `raw_input` and both grants: capture runs.
fn capturing(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
) -> (AnyWindowHandle, Entity<DevicePanel>) {
    let (window, panel) = live_vm(cx, rt);
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = GRANTED;
        let on_screen = p.vm.viewport.get().map(|v| TapRect {
            x: SCREEN_ORIGIN.0,
            y: SCREEN_ORIGIN.1,
            width: f64::from(f32::from(v.size.width)),
            height: f64::from(f32::from(v.size.height)),
        });
        p.vm.capture.viewport_on_screen.set(on_screen);
        p.vm.capture.control.set_viewport(on_screen);
    });
    reactivate(cx, window, &panel);
    vm_event(cx, &panel, VmEvent::Hello(hello(true)));
    assert!(capture_on(cx, &panel), "every condition holds");
    sent(cx, &panel);
    (window, panel)
}

/// What GPUI would see of an event the tap passes on.
enum Gpui {
    /// Nothing reaches the viewport (it lands outside it).
    Nothing,
    KeyDown {
        key: &'static str,
        held: bool,
    },
    KeyUp(&'static str),
    Scroll,
}

/// The whole route of one hardware or posted event: the tap's real decision on the panel's
/// own control, its output to the panel, and, when it passes, GPUI's own input path.
fn route(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
    core: &mut TapCore,
    event: TapEvent,
    gpui: Gpui,
) -> Verdict {
    let control = cx.read(|cx| std::sync::Arc::clone(&panel.read(cx).vm.capture.control));
    let mut outputs = Vec::new();
    let verdict = core.handle(&control.read(&mut None), &event, &mut outputs);
    control.publish(core, &outputs);
    for out in outputs {
        output(cx, window, panel, out);
    }
    if verdict == Verdict::Pass {
        // Where GPUI sees the event: the same place, in window coordinates.
        let viewport = cx
            .read(|cx| panel.read(cx).vm.viewport.get())
            .expect("viewport laid out");
        let at = Point {
            x: viewport.origin.x + px((event.location.x - SCREEN_ORIGIN.0) as f32),
            y: viewport.origin.y + px((event.location.y - SCREEN_ORIGIN.1) as f32),
        };
        // AppKit's current event is this one while GPUI dispatches it.
        update(cx, window, panel, |p, _, _| {
            p.vm.capture.fake.scroll_source = Some(event.source_pid);
        });
        let mut vcx = VisualTestContext::from_window(window, cx);
        match gpui {
            Gpui::Nothing => {}
            Gpui::KeyDown { key, held } => vcx.simulate_event(gpui_kit::KeyDownEvent {
                keystroke: gpui_kit::Keystroke::parse(key).expect("keystroke"),
                is_held: held,
                prefer_character_input: false,
            }),
            Gpui::KeyUp(key) => vcx.simulate_event(gpui_kit::KeyUpEvent {
                keystroke: gpui_kit::Keystroke::parse(key).expect("keystroke"),
            }),
            Gpui::Scroll => vcx.simulate_event(gpui_kit::ScrollEvent {
                position: at,
                delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(-12.0))),
                ..Default::default()
            }),
        }
    }
    verdict
}

/// The viewport's centre, inside the fitted frame, in the tap's global coordinates.
fn inside(cx: &TestAppContext, panel: &Entity<DevicePanel>) -> TapPoint {
    let viewport = cx
        .read(|cx| panel.read(cx).vm.viewport.get())
        .expect("viewport laid out");
    let center = viewport.center();
    TapPoint {
        x: SCREEN_ORIGIN.0 + f64::from(f32::from(center.x - viewport.origin.x)),
        y: SCREEN_ORIGIN.1 + f64::from(f32::from(center.y - viewport.origin.y)),
    }
}

fn hardware_scroll(location: TapPoint, phase: u8, momentum: u8) -> TapEvent {
    TapEvent {
        kind: TapEventKind::ScrollWheel,
        location,
        scroll: TapScroll {
            point_dy: -3,
            fixed_dy: -3.0,
            continuous: true,
            phase,
            momentum,
            ..TapScroll::default()
        },
        ..TapEvent::default()
    }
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
    vm_event(cx, &panel, VmEvent::Hello(hello(true)));
    assert!(!capture_on(cx, &panel), "no Accessibility");
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = TapPermission {
            accessibility: false,
            input_monitoring: true,
        };
    });
    reactivate(cx, window, &panel);
    assert!(!capture_on(cx, &panel), "still no Accessibility");
    // A grant made in System Settings shows once Conn is active again.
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
            VmEvent::Hello(hello(false)),
            VmEvent::Hello(hello(true)),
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
                p.vm_session_mut().config = Some(VmConfig {
                    epoch: 1,
                    logical_width: 1440,
                    logical_height: 900,
                    encoded_width: 1440,
                    encoded_height: 900,
                    mode: None,
                    codec: ScreenCodec::H264,
                });
                p.vm_session_mut().frame_epoch = Some(1);
                p.vm_announce_focus();
            });
        }
        assert!(capture_on(cx, &panel), "{why}: back on");
        sent(cx, &panel);
    }

    // It first starts only with a frame of the current epoch.
    blur(cx, window);
    assert!(!capture_on(cx, &panel), "blurred");
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll], "once");
    update(cx, window, &panel, |p, window, cx| {
        p.vm_session_mut().frame_epoch = None;
        window.focus(&p.vm.focus, cx);
        p.vm_track_focus(window);
    });
    assert!(!capture_on(cx, &panel), "no frame of the epoch yet");
    update(cx, window, &panel, |p, _, _| {
        p.vm_session_mut().frame_epoch = Some(1);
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
    vm_event(cx, &panel, VmEvent::Hello(hello(true)));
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
        p.vm_session_mut().frame_epoch = Some(2);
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

/// After a release, a late focus event brings the viewport's focus back: until a click on
/// the viewport, Conn keeps its shortcuts and nothing typed or forwarded reaches the VM.
fn assert_keyboard_stays_here(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
) {
    let host = std::rc::Rc::new(std::cell::Cell::new(0));
    cx.update(|cx| {
        let host = host.clone();
        cx.bind_keys([gpui_kit::KeyBinding::new("cmd-w", HostShortcut, None)]);
        cx.on_action(move |_: &HostShortcut, _| host.set(host.get() + 1));
    });
    update(cx, window, panel, |p, window, cx| {
        window.focus(&p.vm.focus, cx);
        p.vm_track_focus(window);
    });
    cx.run_until_parked();
    assert!(
        cx.update_window(window, |_, w, cx| panel.read(cx).vm.focus.is_focused(w))
            .expect("window"),
        "the late focus event landed"
    );
    assert!(!capture_on(cx, panel), "focus alone does not capture");
    cx.simulate_keystrokes(window, "cmd-w");
    assert_eq!(host.get(), 1, "Conn handles its own shortcut");
    update(cx, window, panel, |p, window, cx| {
        use gpui_kit::EntityInputHandler as _;
        assert!(
            !p.accepts_text_input(window, cx),
            "no composed text for the VM"
        );
        p.replace_text_in_range(None, "typed", window, cx);
        p.vm_forward_hotkey(&conn_video::distributed::UserInfo::from([
            ("keyCode".to_owned(), 0x00),
            ("modifiers".to_owned(), 0x900),
        ]));
        assert_eq!(
            p.vm.announced.last(),
            Some(&false),
            "the Annotator keeps its hotkey"
        );
    });
    assert!(sent(cx, panel).is_empty(), "no remote input");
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
    // A late focus event does not capture again, nor reopen forwarding; a click does.
    assert_keyboard_stays_here(cx, window, &panel);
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
    assert_keyboard_stays_here(cx, window, &panel);
    VisualTestContext::from_window(window, cx).simulate_mouse_down(
        viewport_center(cx, &panel),
        MouseButton::Left,
        Modifiers::default(),
    );
    assert!(
        capture_on(cx, &panel),
        "only a click on the viewport captures"
    );
}

/// The card's bottom corners cut the viewport off. A press there is on the outer shell: it takes
/// neither the VM's focus nor the keyboard and sends nothing, whether the picture fills the
/// viewport or leaves room around it. A drag from the picture ends there with one release.
#[gpui_kit::test]
fn vm_capture_a_press_beyond_the_cards_curve_never_reaches_the_mac(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    for fills in [true, false] {
        let (window, panel) = capturing(cx, &rt);
        let viewport = cx
            .read(|cx| panel.read(cx).vm.viewport.get())
            .expect("viewport laid out");
        let (width, height) = (
            f32::from(viewport.size.width),
            f32::from(viewport.size.height),
        );
        update(cx, window, &panel, |p, window, cx| {
            // The panel alone fills the window, as it does its card.
            p.card_clip.set(
                gpui_kit::Bounds::new(Point::default(), window.viewport_size()),
                gpui_kit::Corners::all(px(13.5)),
            );
            if fills {
                let config = p.vm_session_mut().config.as_mut().expect("a config");
                config.encoded_width = width as u32;
                config.encoded_height = height as u32;
                config.logical_width = width as u32;
                config.logical_height = height as u32;
            }
            cx.notify();
        });
        sent(cx, &panel);
        let at = |x: f32, y: f32| viewport.origin + Point { x: px(x), y: px(y) };
        let cutouts = [at(width - 2.0, height - 2.0), at(2.0, height - 2.0)];
        let press = |cx: &mut TestAppContext, at: Point<gpui_kit::Pixels>| {
            VisualTestContext::from_window(window, cx).simulate_mouse_down(
                at,
                MouseButton::Left,
                Modifiers::default(),
            );
        };
        let lift = |cx: &mut TestAppContext, at: Point<gpui_kit::Pixels>| {
            VisualTestContext::from_window(window, cx).simulate_mouse_up(
                at,
                MouseButton::Left,
                Modifiers::default(),
            );
        };
        let focused = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                panel.read(cx).vm.focus.is_focused(window)
            })
            .expect("window")
        };
        // While it captures, the press gives the keyboard back, as one beside the viewport does.
        press(cx, cutouts[0]);
        assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
        lift(cx, cutouts[0]);
        for cutout in cutouts {
            press(cx, cutout);
            lift(cx, cutout);
            VisualTestContext::from_window(window, cx).simulate_mouse_move(
                cutout,
                None,
                Modifiers::default(),
            );
            assert_eq!(sent(cx, &panel), [], "filled {fills}: {cutout:?}");
            assert!(!focused(cx), "filled {fills}: {cutout:?}");
            assert!(!capture_on(cx, &panel), "filled {fills}: {cutout:?}");
        }

        // On the picture nothing moved: its middle is its middle. A drag from there, let go in
        // a cutout, releases once, at the picture's edge.
        let middle = viewport_center(cx, &panel);
        press(cx, middle);
        assert!(focused(cx) && capture_on(cx, &panel), "filled {fills}");
        VisualTestContext::from_window(window, cx).simulate_mouse_move(
            cutouts[0],
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        lift(cx, cutouts[0]);
        lift(cx, cutouts[0]);
        let pointer: Vec<_> = sent(cx, &panel)
            .into_iter()
            .filter_map(|message| match message {
                ScreenClientMessage::Pointer { kind, x, y, .. } => Some((kind, x, y)),
                _ => None,
            })
            .collect();
        let near = |a: f32, b: f32| (a - b).abs() < 0.01;
        assert_eq!(
            pointer.iter().map(|p| p.0).collect::<Vec<_>>(),
            [PointerKind::Down, PointerKind::Move, PointerKind::Up],
            "filled {fills}"
        );
        assert!(
            near(pointer[0].1, 0.5) && near(pointer[0].2, 0.5),
            "{pointer:?}"
        );
        for end in &pointer[1..] {
            assert!(near(end.1, 1.0) && near(end.2, 1.0), "{pointer:?}");
        }
        // Just inside the curve the filled picture takes the press, where it always mapped to.
        let inside = at(width - 6.0, height - 6.0);
        press(cx, inside);
        lift(cx, inside);
        let presses: Vec<_> = sent(cx, &panel)
            .into_iter()
            .filter_map(|message| match message {
                ScreenClientMessage::Pointer {
                    kind: PointerKind::Down,
                    x,
                    y,
                    ..
                } => Some((x, y)),
                _ => None,
            })
            .collect();
        if fills {
            assert_eq!(presses.len(), 1);
            assert!(near(presses[0].0, 1.0 - 6.0 / width), "{presses:?}");
            assert!(near(presses[0].1, 1.0 - 6.0 / height), "{presses:?}");
        } else {
            assert_eq!(presses, [], "beside the picture");
        }
    }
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

fn v(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
    phase: TapKeyPhase,
    repeat: bool,
) {
    output(
        cx,
        window,
        panel,
        TapOutput::Key {
            phase,
            keycode: keycode::ANSI_V,
            mods: held(true),
            repeat,
        },
    );
}

fn host_clipboard(cx: &mut TestAppContext, text: &str) {
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.into())));
}

fn write(text: &str) -> ScreenClientMessage {
    ScreenClientMessage::SetClipboard { text: text.into() }
}

fn failed(cx: &mut TestAppContext, panel: &Entity<DevicePanel>) {
    vm_event(
        cx,
        panel,
        VmEvent::ServerError {
            code: "clipboard_failed".into(),
            message: "the pasteboard refused the text".into(),
        },
    );
}

/// Command and V down with capture: the paste's write goes out now or after the one ahead.
fn press_raw(cx: &mut TestAppContext, window: AnyWindowHandle, panel: &Entity<DevicePanel>) {
    output(
        cx,
        window,
        panel,
        key(TapKeyPhase::Down, keycode::COMMAND, held(true)),
    );
    v(cx, window, panel, TapKeyPhase::Down, false);
}

const V_DOWN: fn() -> ScreenClientMessage =
    || raw(RawKeyPhase::Down, keycode::ANSI_V, mods::COMMAND);
const V_UP: fn() -> ScreenClientMessage = || raw(RawKeyPhase::Up, keycode::ANSI_V, mods::COMMAND);

#[gpui_kit::test]
fn vm_capture_each_paste_writes_after_the_one_ahead_pressed_its_v(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    // A clipboard utility pastes two snippets before the first round trip completes.
    host_clipboard(cx, "snippet-a");
    press_raw(cx, window, &panel);
    v(cx, window, &panel, TapKeyPhase::Up, false);
    host_clipboard(cx, "snippet-b");
    v(cx, window, &panel, TapKeyPhase::Down, false);
    let first = sent(cx, &panel);
    assert_eq!(first[1..], [write("snippet-a")], "B waits for A's V");
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(
        sent(cx, &panel),
        [V_DOWN(), V_UP(), write("snippet-b")],
        "A's V reads A, then B is written"
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(sent(cx, &panel), [V_DOWN()], "B's V, still held");
    // Held past the repeat delay after its acknowledgement: no second paste.
    for _ in 0..3 {
        v(cx, window, &panel, TapKeyPhase::Down, true);
    }
    assert!(sent(cx, &panel).is_empty(), "a pasted V does not repeat");
    v(cx, window, &panel, TapKeyPhase::Up, false);
    assert_eq!(sent(cx, &panel), [V_UP()]);
    // Ordinary keys still repeat.
    output(cx, window, &panel, key(TapKeyPhase::Down, 0x00, held(true)));
    output(
        cx,
        window,
        &panel,
        TapOutput::Key {
            phase: TapKeyPhase::Down,
            keycode: 0x00,
            mods: held(true),
            repeat: true,
        },
    );
    assert_eq!(sent(cx, &panel).len(), 2, "a held key repeats");
}

#[gpui_kit::test]
fn vm_capture_a_timed_out_writes_late_answer_does_not_fire_its_retry(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    host_clipboard(cx, "snippet-a");
    press_raw(cx, window, &panel);
    v(cx, window, &panel, TapKeyPhase::Up, false);
    advance(cx, 1501);
    host_clipboard(cx, "snippet-b");
    v(cx, window, &panel, TapKeyPhase::Down, false);
    assert_eq!(
        sent(cx, &panel)[1..],
        [write("snippet-a"), write("snippet-b")][..]
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert!(
        sent(cx, &panel).is_empty(),
        "the old write's answer fires nothing"
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(
        sent(cx, &panel),
        [V_DOWN()],
        "the retry's own answer pastes it"
    );
}

#[gpui_kit::test]
fn vm_capture_a_refused_write_retires_its_paste_and_the_retry_pastes(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    host_clipboard(cx, "snippet-a");
    press_raw(cx, window, &panel);
    v(cx, window, &panel, TapKeyPhase::Up, false);
    sent(cx, &panel);
    failed(cx, &panel);
    assert!(sent(cx, &panel).is_empty(), "nothing pasted");
    assert!(
        labels(cx, window)
            .iter()
            .any(|l| l == "the pasteboard refused the text (clipboard_failed)")
    );
    // A retry on the same socket pastes once its own write is acknowledged.
    v(cx, window, &panel, TapKeyPhase::Down, false);
    assert_eq!(sent(cx, &panel), [write("snippet-a")]);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(sent(cx, &panel), [V_DOWN()]);
    v(cx, window, &panel, TapKeyPhase::Up, false);
    sent(cx, &panel);
    // A retry sooner, while the refused write is still out, waits for its answer.
    v(cx, window, &panel, TapKeyPhase::Down, false);
    v(cx, window, &panel, TapKeyPhase::Up, false);
    host_clipboard(cx, "snippet-b");
    v(cx, window, &panel, TapKeyPhase::Down, false);
    assert_eq!(sent(cx, &panel), [write("snippet-a")]);
    failed(cx, &panel);
    assert_eq!(
        sent(cx, &panel),
        [write("snippet-b")],
        "the refused press never pastes"
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(
        sent(cx, &panel),
        [V_DOWN()],
        "the retry pastes its own clipboard once"
    );
}

#[gpui_kit::test]
fn vm_capture_an_empty_clipboard_paste_never_repeats(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    // No local text (an image, say): the VM's own clipboard is pasted, once.
    press_raw(cx, window, &panel);
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::COMMAND, mods::COMMAND),
            V_DOWN()
        ]
    );
    v(cx, window, &panel, TapKeyPhase::Down, true);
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
    for _ in 0..3 {
        v(cx, window, &panel, TapKeyPhase::Down, true);
    }
    assert!(sent(cx, &panel).is_empty(), "no extra paste, no stray v");
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::ANSI_V, held(false)),
    );
    assert_eq!(sent(cx, &panel), [raw(RawKeyPhase::Up, keycode::ANSI_V, 0)]);
}

#[gpui_kit::test]
fn vm_capture_todays_paste_path_keeps_writes_and_pastes_in_order(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    // No raw input: Cmd+V takes today's path.
    let (window, panel) = live_vm(cx, &rt);
    let tap_v = |epoch| {
        [KeyPhase::Down, KeyPhase::Up].map(|phase| ScreenClientMessage::Key {
            epoch,
            phase,
            key: "v".into(),
            mods: mods::COMMAND,
        })
    };
    let paste = |cx: &mut TestAppContext, text: &str| {
        host_clipboard(cx, text);
        cx.simulate_keystrokes(window, "cmd-v");
        key_up(cx, window, "cmd-v");
    };
    paste(cx, "snippet-a");
    paste(cx, "snippet-b");
    assert_eq!(sent(cx, &panel), [write("snippet-a")], "B waits for A's V");
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    let [down, up] = tap_v(1);
    assert_eq!(sent(cx, &panel), [down, up, write("snippet-b")]);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(sent(cx, &panel), tap_v(1));
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert!(
        sent(cx, &panel).is_empty(),
        "an answer with no write does nothing"
    );

    // A timed-out paste's answer arriving during its retry does not fire the retry.
    paste(cx, "snippet-a");
    advance(cx, 1501);
    paste(cx, "snippet-b");
    assert_eq!(sent(cx, &panel), [write("snippet-a"), write("snippet-b")]);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert!(sent(cx, &panel).is_empty(), "the timed-out write's answer");
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(sent(cx, &panel), tap_v(1), "the retry's own answer");

    // A refused write, then a retry on the same socket.
    paste(cx, "snippet-a");
    sent(cx, &panel);
    failed(cx, &panel);
    paste(cx, "snippet-a");
    assert_eq!(sent(cx, &panel), [write("snippet-a")]);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(sent(cx, &panel), tap_v(1), "the retry pastes");

    // A display change drops the paste; its answer after the new frame does nothing.
    paste(cx, "snippet-a");
    sent(cx, &panel);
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
    update(cx, window, &panel, |p, _, _| {
        p.vm_session_mut().frame_epoch = Some(2);
        p.vm_announce_focus();
    });
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert!(
        sent(cx, &panel).is_empty(),
        "no paste lands on the new layout"
    );
    paste(cx, "snippet-b");
    assert_eq!(sent(cx, &panel), [write("snippet-b")]);
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(sent(cx, &panel), tap_v(2), "a fresh paste on the new epoch");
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
        p.vm_session_mut().frame_epoch = Some(2);
        p.vm_announce_focus();
    });
    ack_does_nothing(cx, "epoch change");
    sent(cx, &panel);
    // Back on epoch 1 for the rest.
    update(cx, window, &panel, |p, _, _| {
        if let Some(config) = p.vm_session_mut().config.as_mut() {
            config.epoch = 1;
        }
        p.vm_session_mut().frame_epoch = Some(1);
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
    // A scroll another app posts over the viewport takes today's path, once.
    let mut core = TapCore::default();
    let inside = inside(cx, &panel);
    let posted = TapEvent {
        source_pid: 4242,
        ..hardware_scroll(inside, 0, 0)
    };
    assert_eq!(
        route(cx, window, &panel, &mut core, posted, Gpui::Scroll),
        Verdict::Pass
    );
    let legacy = sent(cx, &panel);
    assert!(
        matches!(
            legacy.as_slice(),
            [ScreenClientMessage::Pointer {
                kind: PointerKind::Scroll,
                fixed_dy: None,
                scroll_phase: None,
                ..
            }]
        ),
        "one legacy scroll: {legacy:?}"
    );
    // A gesture that began outside stays this Mac's over the viewport, momentum included.
    let outside = TapPoint { x: 5.0, y: 5.0 };
    for (location, phase, momentum, gpui) in [
        (outside, 1, 0, Gpui::Nothing),
        (inside, 2, 0, Gpui::Scroll),
        (inside, 4, 0, Gpui::Scroll),
        (inside, 0, 1, Gpui::Scroll),
        (inside, 0, 3, Gpui::Scroll),
    ] {
        let event = hardware_scroll(location, phase, momentum);
        assert_eq!(
            route(cx, window, &panel, &mut core, event, gpui),
            Verdict::Pass
        );
    }
    assert!(
        sent(cx, &panel).is_empty(),
        "local momentum is never forwarded"
    );
    // Momentum of a gesture that began outside may cross the viewport without reaching it
    // (it stays routed to its own window); an independent posted scroll then still counts.
    let elsewhere = TapPoint {
        x: inside.x + 30.0,
        y: inside.y + 10.0,
    };
    for (event, gpui) in [
        (hardware_scroll(outside, 1, 0), Gpui::Nothing),
        (hardware_scroll(inside, 0, 2), Gpui::Nothing),
        (
            TapEvent {
                source_pid: 4242,
                ..hardware_scroll(elsewhere, 0, 0)
            },
            Gpui::Scroll,
        ),
    ] {
        assert_eq!(
            route(cx, window, &panel, &mut core, event, gpui),
            Verdict::Pass
        );
    }
    assert_eq!(
        sent(cx, &panel).len(),
        1,
        "only the posted scroll reaches the viewed Mac"
    );
    // A gesture that began inside goes through the tap only: no double scroll.
    for phase in [1, 2, 4] {
        let event = hardware_scroll(inside, phase, 0);
        assert_eq!(
            route(cx, window, &panel, &mut core, event, Gpui::Scroll),
            Verdict::Swallow
        );
    }
    let forwarded = sent(cx, &panel);
    assert_eq!(forwarded.len(), 3);
    assert!(
        forwarded.iter().all(|m| matches!(
            m,
            ScreenClientMessage::Pointer {
                fixed_dy: Some(_),
                ..
            }
        )),
        "whole events only: {forwarded:?}"
    );
}

#[gpui_kit::test]
fn vm_capture_a_scroll_posted_past_the_hid_tap_takes_todays_path_once(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    // Posted at the session tap: GPUI sees it with no HID callback before it.
    let scroll = |cx: &mut TestAppContext, source| {
        update(cx, window, &panel, |p, _, _| {
            p.vm.capture.fake.scroll_source = source
        });
        VisualTestContext::from_window(window, cx).simulate_event(gpui_kit::ScrollEvent {
            position: viewport_center(cx, &panel),
            delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(-12.0))),
            ..Default::default()
        });
        sent(cx, &panel)
    };
    let posted = scroll(cx, Some(4242));
    assert!(
        matches!(
            posted.as_slice(),
            [ScreenClientMessage::Pointer {
                kind: PointerKind::Scroll,
                fixed_dy: None,
                ..
            }]
        ),
        "one legacy scroll: {posted:?}"
    );
    assert!(scroll(cx, Some(0)).is_empty(), "hardware left to this Mac");
    assert!(scroll(cx, None).is_empty(), "no scroll being dispatched");
}

#[gpui_kit::test]
fn vm_capture_a_tap_disabled_during_cmd_v_drops_the_paste_and_a_retry_works(
    cx: &mut TestAppContext,
) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    host_clipboard(cx, "snippet-a");
    let mut core = TapCore::default();
    let cmd =
        conn_video::event_tap::flags::COMMAND | conn_video::event_tap::flags::DEVICE_LEFT_COMMAND;
    let key_event = |kind, keycode, flags| TapEvent {
        kind,
        keycode,
        flags,
        ..TapEvent::default()
    };
    let press = |cx: &mut TestAppContext, core: &mut TapCore| {
        for (event, gpui) in [
            (
                key_event(TapEventKind::FlagsChanged, keycode::COMMAND, cmd),
                Gpui::Nothing,
            ),
            (
                key_event(TapEventKind::KeyDown, keycode::ANSI_V, cmd),
                Gpui::KeyDown {
                    key: "cmd-v",
                    held: false,
                },
            ),
        ] {
            assert_eq!(
                route(cx, window, &panel, core, event, gpui),
                Verdict::Swallow
            );
        }
    };
    press(cx, &mut core);
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::COMMAND, mods::COMMAND),
            write("snippet-a"),
        ]
    );
    // macOS turns the tap off on a busy Mac, before the answer.
    let disabled = TapEvent {
        kind: TapEventKind::TapDisabled,
        ..TapEvent::default()
    };
    assert_eq!(
        route(cx, window, &panel, &mut core, disabled, Gpui::Nothing),
        Verdict::Pass
    );
    assert_eq!(sent(cx, &panel), [ScreenClientMessage::ReleaseAll]);
    assert!(capture_on(cx, &panel), "on again: every condition holds");
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert!(
        sent(cx, &panel).is_empty(),
        "the late answer pastes nothing"
    );
    // The forgotten V and Command go up on this Mac; nothing reaches the VM.
    for (event, gpui) in [
        (
            key_event(TapEventKind::KeyUp, keycode::ANSI_V, cmd),
            Gpui::KeyUp("cmd-v"),
        ),
        (
            key_event(TapEventKind::FlagsChanged, keycode::COMMAND, 0),
            Gpui::Nothing,
        ),
    ] {
        assert_eq!(
            route(cx, window, &panel, &mut core, event, gpui),
            Verdict::Pass
        );
    }
    assert!(sent(cx, &panel).is_empty());
    // A fresh Cmd+V pastes once, on its own answer.
    press(cx, &mut core);
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::COMMAND, mods::COMMAND),
            write("snippet-a"),
        ]
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(sent(cx, &panel), [V_DOWN()], "the retry pastes");
    let up = key_event(TapEventKind::KeyUp, keycode::ANSI_V, cmd);
    assert_eq!(
        route(cx, window, &panel, &mut core, up, Gpui::Nothing),
        Verdict::Swallow
    );
    assert_eq!(sent(cx, &panel), [V_UP()]);
}

#[gpui_kit::test]
fn vm_capture_shift_lifted_before_the_answer_is_put_back_at_once(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    host_clipboard(cx, "snippet-a");
    let cmd_shift = TapModifiers {
        command: true,
        shift: true,
        ..TapModifiers::default()
    };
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
        key(TapKeyPhase::Down, keycode::SHIFT, cmd_shift),
    );
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Down, keycode::ANSI_V, cmd_shift),
    );
    // Shift goes up first; Command and V stay down through the answer.
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::SHIFT, held(true)),
    );
    let both = mods::COMMAND | mods::SHIFT;
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::COMMAND, mods::COMMAND),
            raw(RawKeyPhase::Down, keycode::SHIFT, both),
            write("snippet-a"),
            raw(RawKeyPhase::Up, keycode::SHIFT, mods::COMMAND),
        ]
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::ANSI_V, both),
            raw(RawKeyPhase::Up, keycode::ANSI_V, mods::COMMAND),
        ],
        "Cmd+Shift+V, then what is held now: the VM lets go of Shift"
    );
    for _ in 0..3 {
        v(cx, window, &panel, TapKeyPhase::Down, true);
    }
    assert!(sent(cx, &panel).is_empty(), "no repeats");
    // A Cmd+click before V goes up is no Cmd+Shift+click.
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
        "a Cmd+click"
    );
    v(cx, window, &panel, TapKeyPhase::Up, false);
    assert!(sent(cx, &panel).is_empty(), "no second V up");
}

#[gpui_kit::test]
fn vm_capture_an_input_monitoring_grant_replaces_a_keyless_tap(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    let fake = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let fake = &panel.read(cx).vm.capture.fake;
            (fake.created, fake.creations)
        })
    };
    // Accessibility alone: macOS may create the tap without its keyboard events.
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = TapPermission {
            accessibility: true,
            input_monitoring: false,
        };
    });
    reactivate(cx, window, &panel);
    vm_event(cx, &panel, VmEvent::Hello(hello(true)));
    assert!(capture_on(cx, &panel));
    assert_eq!(fake(cx), (true, 1), "the keyless tap");
    // Away to System Settings: capture ends, the tap is kept.
    VisualTestContext::from_window(window, cx).deactivate_window();
    assert!(!capture_on(cx, &panel));
    assert_eq!(fake(cx), (true, 1));
    // Input Monitoring granted there; back in Conn a new tap is asked for.
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = GRANTED
    });
    cx.update_window(window, |_, w, _| w.activate_window())
        .expect("window");
    cx.run_until_parked();
    reactivate(cx, window, &panel);
    assert!(capture_on(cx, &panel), "captures again");
    assert_eq!(fake(cx), (true, 2), "with a replacement tap");
    sent(cx, &panel);
    // A shortcut through the replacement tap goes to the viewed Mac.
    for out in [
        key(TapKeyPhase::Down, keycode::COMMAND, held(true)),
        key(TapKeyPhase::Down, keycode::SPACE, held(true)),
    ] {
        output(cx, window, &panel, out);
    }
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::COMMAND, mods::COMMAND),
            raw(RawKeyPhase::Down, keycode::SPACE, mods::COMMAND),
        ]
    );
    // A grant that changes while capture runs ends it, then a new tap takes over.
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = TapPermission {
            accessibility: true,
            input_monitoring: false,
        };
    });
    reactivate(cx, window, &panel);
    assert!(sent(cx, &panel).contains(&ScreenClientMessage::ReleaseAll));
    assert_eq!(fake(cx), (true, 3));
    // Nothing changed: the tap is kept.
    reactivate(cx, window, &panel);
    assert_eq!(fake(cx), (true, 3));
}

#[gpui_kit::test]
fn vm_capture_command_lifted_before_the_answer_is_put_back_at_once(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    host_clipboard(cx, "snippet-a");
    press_raw(cx, window, &panel);
    // Command goes up first; V stays down through the answer.
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::COMMAND, held(false)),
    );
    assert_eq!(
        sent(cx, &panel),
        [
            raw(RawKeyPhase::Down, keycode::COMMAND, mods::COMMAND),
            write("snippet-a"),
            raw(RawKeyPhase::Up, keycode::COMMAND, 0),
        ]
    );
    vm_event(cx, &panel, VmEvent::ClipboardAck);
    assert_eq!(
        sent(cx, &panel),
        [V_DOWN(), raw(RawKeyPhase::Up, keycode::ANSI_V, 0)],
        "the paste, then what is held now: the VM lets go of Command"
    );
    for _ in 0..3 {
        output(
            cx,
            window,
            &panel,
            TapOutput::Key {
                phase: TapKeyPhase::Down,
                keycode: keycode::ANSI_V,
                mods: held(false),
                repeat: true,
            },
        );
    }
    assert!(sent(cx, &panel).is_empty(), "no repeats");
    // A plain click before V goes up carries no Command.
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
                mods: 0,
                ..
            }]
        ),
        "a plain click"
    );
    output(
        cx,
        window,
        &panel,
        key(TapKeyPhase::Up, keycode::ANSI_V, held(false)),
    );
    assert!(sent(cx, &panel).is_empty(), "no second V up");
}

#[gpui_kit::test]
fn vm_capture_keys_held_before_capture_never_repeat_into_the_viewed_mac(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = capturing(cx, &rt);
    let mut core = TapCore::default();
    // Backspace went down before the click that started capture: its repeats would reach the
    // viewer through GPUI as legacy keys if the tap passed them.
    let backspace = |autorepeat, source_pid| TapEvent {
        kind: TapEventKind::KeyDown,
        keycode: 0x33,
        autorepeat,
        source_pid,
        ..TapEvent::default()
    };
    for _ in 0..3 {
        let verdict = route(
            cx,
            window,
            &panel,
            &mut core,
            backspace(true, 0),
            Gpui::KeyDown {
                key: "backspace",
                held: true,
            },
        );
        assert_eq!(verdict, Verdict::Swallow);
    }
    let up = TapEvent {
        kind: TapEventKind::KeyUp,
        keycode: 0x33,
        ..TapEvent::default()
    };
    assert_eq!(
        route(cx, window, &panel, &mut core, up, Gpui::KeyUp("backspace")),
        Verdict::Pass,
        "its release reaches this Mac"
    );
    assert!(
        sent(cx, &panel).is_empty(),
        "nothing deleted on the viewed Mac"
    );
    // A Backspace another app posts still takes today's path, once.
    let verdict = route(
        cx,
        window,
        &panel,
        &mut core,
        backspace(false, 4242),
        Gpui::KeyDown {
            key: "backspace",
            held: false,
        },
    );
    assert_eq!(verdict, Verdict::Pass);
    assert_eq!(
        sent(cx, &panel),
        [ScreenClientMessage::Key {
            epoch: 1,
            phase: KeyPhase::Down,
            key: "backspace".into(),
            mods: 0,
        }]
    );
}

#[gpui_kit::test]
fn vm_capture_cmd_click_keeps_its_command_when_the_tap_gets_no_keys(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = live_vm(cx, &rt);
    update(cx, window, &panel, |p, _, _| {
        p.vm.capture.fake.os_permission = TapPermission {
            accessibility: true,
            input_monitoring: false,
        };
    });
    reactivate(cx, window, &panel);
    vm_event(cx, &panel, VmEvent::Hello(hello(true)));
    assert!(
        capture_on(cx, &panel),
        "the tap exists without Input Monitoring"
    );
    sent(cx, &panel);
    VisualTestContext::from_window(window, cx).simulate_mouse_down(
        viewport_center(cx, &panel),
        MouseButton::Left,
        Modifiers {
            platform: true,
            ..Modifiers::default()
        },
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
        "the event's own Command"
    );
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
    vm_event(cx, &panel, VmEvent::Hello(hello(true)));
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

    vm_event(cx, &panel, VmEvent::Hello(hello(true)));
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
        "the first click also asks, so Conn is listed"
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
