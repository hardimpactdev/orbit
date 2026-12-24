//! The capture decisions, fed synthetic events: no tap and no permission needed.

use super::*;

const VIEWPORT: TapRect = TapRect {
    x: 100.0,
    y: 100.0,
    width: 400.0,
    height: 300.0,
};
const INSIDE: TapPoint = TapPoint { x: 200.0, y: 200.0 };
const OUTSIDE: TapPoint = TapPoint { x: 20.0, y: 20.0 };

/// A core and the inputs the view would give it, capturing.
struct Rig {
    core: TapCore,
    inputs: TapInputs,
}

impl Rig {
    fn capturing() -> Self {
        Self {
            core: TapCore::default(),
            inputs: TapInputs {
                want: true,
                generation: 1,
                viewport: Some(VIEWPORT),
                ..TapInputs::default()
            },
        }
    }

    fn feed(&mut self, event: TapEvent) -> (Verdict, Vec<TapOutput>) {
        let mut out = Vec::new();
        let verdict = self.core.handle(&self.inputs, &event, &mut out);
        (verdict, out)
    }

    /// Feeds `event`, expecting it swallowed, and returns what the view hears.
    fn swallow(&mut self, event: TapEvent) -> Vec<TapOutput> {
        let (verdict, out) = self.feed(event);
        assert_eq!(verdict, Verdict::Swallow, "{event:?} stays off this Mac");
        out
    }

    /// Feeds `event`, expecting it to reach this Mac with nothing for the view.
    fn pass(&mut self, event: TapEvent) {
        let (verdict, out) = self.feed(event);
        assert_eq!(verdict, Verdict::Pass, "{event:?} reaches this Mac");
        assert!(out.is_empty(), "{event:?} sends nothing: {out:?}");
    }
}

fn key(kind: TapEventKind, keycode: u16, event_flags: u64) -> TapEvent {
    TapEvent {
        kind,
        keycode,
        flags: event_flags,
        ..TapEvent::default()
    }
}

fn down(keycode: u16, event_flags: u64) -> TapEvent {
    key(TapEventKind::KeyDown, keycode, event_flags)
}

fn up(keycode: u16, event_flags: u64) -> TapEvent {
    key(TapEventKind::KeyUp, keycode, event_flags)
}

fn flags_changed(keycode: u16, event_flags: u64) -> TapEvent {
    key(TapEventKind::FlagsChanged, keycode, event_flags)
}

const CMD: u64 = flags::COMMAND | flags::DEVICE_LEFT_COMMAND;
const CTRL: u64 = flags::CONTROL | flags::DEVICE_LEFT_CONTROL;
const OPT: u64 = flags::OPTION | flags::DEVICE_LEFT_OPTION;
const SHIFT: u64 = flags::SHIFT | flags::DEVICE_LEFT_SHIFT;

const COMMAND_HELD: TapModifiers = TapModifiers {
    command: true,
    shift: false,
    control: false,
    option: false,
    function: false,
    caps_lock: false,
};

fn sent(phase: TapKeyPhase, keycode: u16, mods: TapModifiers) -> TapOutput {
    TapOutput::Key {
        phase,
        keycode,
        mods,
        repeat: false,
    }
}

#[test]
fn event_tap_cmd_space_and_cmd_tab_are_sent_once_and_swallowed() {
    let mut rig = Rig::capturing();
    let none = TapModifiers::default();
    assert_eq!(
        rig.swallow(flags_changed(keycode::COMMAND, CMD)),
        [sent(TapKeyPhase::Down, keycode::COMMAND, COMMAND_HELD)]
    );
    for k in [keycode::SPACE, keycode::TAB] {
        assert_eq!(
            rig.swallow(down(k, CMD)),
            [sent(TapKeyPhase::Down, k, COMMAND_HELD)]
        );
        assert_eq!(
            rig.swallow(up(k, CMD)),
            [sent(TapKeyPhase::Up, k, COMMAND_HELD)]
        );
    }
    assert_eq!(
        rig.swallow(flags_changed(keycode::COMMAND, 0)),
        [sent(TapKeyPhase::Up, keycode::COMMAND, none)]
    );
    assert_eq!(rig.core.modifiers(), none, "nothing stays held");
}

#[test]
fn event_tap_standalone_modifiers_are_sent_once_each() {
    let mut rig = Rig::capturing();
    let shift = TapModifiers {
        shift: true,
        ..TapModifiers::default()
    };
    assert_eq!(
        rig.swallow(flags_changed(keycode::SHIFT, SHIFT)),
        [sent(TapKeyPhase::Down, keycode::SHIFT, shift)]
    );
    // The other side joins and leaves: Shift stays held throughout.
    let both = SHIFT | flags::DEVICE_RIGHT_SHIFT;
    assert_eq!(
        rig.swallow(flags_changed(keycode::RIGHT_SHIFT, both)),
        [sent(TapKeyPhase::Down, keycode::RIGHT_SHIFT, shift)]
    );
    assert_eq!(
        rig.swallow(flags_changed(keycode::RIGHT_SHIFT, SHIFT)),
        [sent(TapKeyPhase::Up, keycode::RIGHT_SHIFT, shift)]
    );
    assert!(
        rig.swallow(flags_changed(keycode::SHIFT, SHIFT)).is_empty(),
        "a repeated change of a held side sends nothing"
    );
    assert_eq!(
        rig.swallow(flags_changed(keycode::SHIFT, 0)),
        [sent(
            TapKeyPhase::Up,
            keycode::SHIFT,
            TapModifiers::default()
        )]
    );
    // Caps Lock toggles: its state rides on the event.
    let caps = TapModifiers {
        caps_lock: true,
        ..TapModifiers::default()
    };
    assert_eq!(
        rig.swallow(flags_changed(keycode::CAPS_LOCK, flags::ALPHA_SHIFT)),
        [sent(TapKeyPhase::Flags, keycode::CAPS_LOCK, caps)]
    );
    assert_eq!(
        rig.swallow(flags_changed(keycode::CAPS_LOCK, 0)),
        [sent(
            TapKeyPhase::Flags,
            keycode::CAPS_LOCK,
            TapModifiers::default()
        )]
    );
}

#[test]
fn event_tap_key_repeats_follow_their_press() {
    let mut rig = Rig::capturing();
    rig.swallow(down(0x00, 0));
    let repeat = TapEvent {
        autorepeat: true,
        ..down(0x00, 0)
    };
    assert_eq!(
        rig.swallow(repeat),
        [TapOutput::Key {
            phase: TapKeyPhase::Down,
            keycode: 0x00,
            mods: TapModifiers::default(),
            repeat: true,
        }]
    );
    assert_eq!(rig.swallow(up(0x00, 0)).len(), 1);
}

#[test]
fn event_tap_a_key_held_before_capture_stays_on_this_mac() {
    let mut rig = Rig::capturing();
    // Backspace and Command went down before capture started. Its repeats go nowhere (the
    // viewer is this Mac's focused app and would send them on); its release reaches this Mac.
    for _ in 0..3 {
        let out = rig.swallow(TapEvent {
            autorepeat: true,
            ..down(0x33, CMD)
        });
        assert!(out.is_empty(), "a pre-capture repeat is not sent");
    }
    rig.pass(up(0x33, CMD));
    // A posted repeat still passes, for the viewer's own path.
    rig.pass(TapEvent {
        autorepeat: true,
        source_pid: 4242,
        ..down(0x33, CMD)
    });
    rig.pass(flags_changed(keycode::COMMAND, 0));
    // A Tab while that Command was held goes to the viewed Mac without it.
    assert_eq!(
        rig.swallow(down(keycode::TAB, CMD)),
        [sent(
            TapKeyPhase::Down,
            keycode::TAB,
            TapModifiers::default()
        )]
    );
}

#[test]
fn event_tap_capture_follows_the_view() {
    let mut rig = Rig::capturing();
    rig.inputs.want = false;
    rig.pass(down(0x00, 0));
    rig.inputs.want = true;
    rig.pass(down(0x01, 0));
    // Capture starts only with a new generation, and afresh.
    rig.inputs.generation = 2;
    assert_eq!(rig.swallow(down(0x02, 0)).len(), 1);
    rig.inputs.want = false;
    rig.pass(up(0x02, 0));
    rig.inputs.want = true;
    rig.inputs.generation = 3;
    rig.pass(up(0x02, 0));
}

#[test]
fn event_tap_events_other_apps_post_pass_untouched() {
    let mut rig = Rig::capturing();
    for event in [
        down(0x00, 0),
        up(0x00, 0),
        flags_changed(keycode::COMMAND, CMD),
        down(keycode::SPACE, CMD),
        scroll_event(INSIDE, 1, 0),
    ] {
        rig.pass(TapEvent {
            source_pid: 4242,
            ..event
        });
    }
    assert_eq!(rig.core.modifiers(), TapModifiers::default());
}

#[test]
fn event_tap_a_display_change_forgets_held_keys_and_drops_input() {
    let mut rig = Rig::capturing();
    rig.swallow(flags_changed(keycode::COMMAND, CMD));
    rig.swallow(down(0x00, CMD));
    rig.inputs.forget += 1;
    rig.inputs.blocked = true;
    // Cmd+Q never reaches Commander, and nothing is sent until the new epoch shows.
    assert!(rig.swallow(down(0x0C, CMD)).is_empty());
    assert!(rig.swallow(up(0x0C, CMD)).is_empty());
    assert!(
        rig.swallow(up(0x00, CMD)).is_empty(),
        "forgotten: swallowed"
    );
    assert_eq!(rig.core.modifiers(), TapModifiers::default());
    rig.inputs.blocked = false;
    assert!(
        rig.swallow(flags_changed(keycode::COMMAND, 0)).is_empty(),
        "the forgotten Command's release is not sent"
    );
    assert_eq!(rig.swallow(down(0x0C, 0)).len(), 1, "input resumes");
    // The release chord still works while blocked.
    rig.inputs.blocked = true;
    rig.swallow(flags_changed(keycode::CONTROL, CTRL));
    assert_eq!(
        rig.swallow(flags_changed(keycode::OPTION, CTRL | OPT)),
        [TapOutput::Released]
    );
}

#[test]
fn event_tap_macos_disabling_the_tap_forgets_held_keys() {
    let mut rig = Rig::capturing();
    rig.swallow(down(0x00, 0));
    let disabled = TapEvent {
        kind: TapEventKind::TapDisabled,
        ..TapEvent::default()
    };
    let (verdict, out) = rig.feed(disabled);
    assert_eq!((verdict, out), (Verdict::Pass, vec![TapOutput::Disabled]));
    rig.pass(up(0x00, 0));
    assert_eq!(
        TapEventKind::from_cg(0xFFFF_FFFE),
        TapEventKind::TapDisabled
    );
    assert_eq!(
        TapEventKind::from_cg(0xFFFF_FFFF),
        TapEventKind::TapDisabled
    );
}

#[test]
fn event_tap_release_chord_in_both_orders_never_sends_its_second_key() {
    for (first, first_flags, second, both) in [
        (keycode::CONTROL, CTRL, keycode::OPTION, CTRL | OPT),
        (keycode::OPTION, OPT, keycode::CONTROL, CTRL | OPT),
        (
            keycode::RIGHT_OPTION,
            flags::OPTION | flags::DEVICE_RIGHT_OPTION,
            keycode::RIGHT_CONTROL,
            flags::CONTROL
                | flags::OPTION
                | flags::DEVICE_RIGHT_OPTION
                | flags::DEVICE_RIGHT_CONTROL,
        ),
    ] {
        let mut rig = Rig::capturing();
        assert_eq!(rig.swallow(flags_changed(first, first_flags)).len(), 1);
        assert_eq!(
            rig.swallow(flags_changed(second, both)),
            [TapOutput::Released]
        );
        assert!(rig.core.is_releasing());
        let control = TapControl::default();
        control.publish(&rig.core, &[TapOutput::Released]);
        assert!(
            control.is_latched() && control.is_releasing(),
            "latched at once"
        );
        // The rest of the chord stays here; other keys go to this Mac.
        assert!(
            rig.swallow(flags_changed(first, both & !first_flags))
                .is_empty()
        );
        rig.pass(down(0x00, both & !first_flags));
        rig.pass(up(0x00, both & !first_flags));
        assert!(rig.swallow(flags_changed(second, 0)).is_empty());
        assert!(!rig.core.is_releasing(), "both up: off");
        rig.pass(flags_changed(first, first_flags));
        rig.pass(down(0x00, first_flags));
    }
}

#[test]
fn event_tap_release_chord_with_esc_and_other_keys_held() {
    let mut rig = Rig::capturing();
    rig.swallow(down(0x00, 0));
    rig.swallow(flags_changed(keycode::CONTROL, CTRL));
    assert_eq!(
        rig.swallow(flags_changed(keycode::OPTION, CTRL | OPT)),
        [TapOutput::Released]
    );
    assert!(rig.swallow(down(keycode::ESCAPE, CTRL | OPT)).is_empty());
    assert!(rig.swallow(up(keycode::ESCAPE, CTRL | OPT)).is_empty());
    // The key held through the chord goes up on this Mac.
    rig.pass(up(0x00, CTRL | OPT));
    rig.swallow(flags_changed(keycode::OPTION, CTRL));
    rig.swallow(flags_changed(keycode::CONTROL, 0));
    rig.pass(down(keycode::ESCAPE, 0));
}

#[test]
fn event_tap_release_needs_no_view_and_never_recaptures_by_itself() {
    // The view never answers: the core alone ends capture and keeps it ended.
    let mut rig = Rig::capturing();
    rig.swallow(flags_changed(keycode::OPTION, OPT));
    rig.swallow(flags_changed(keycode::CONTROL, CTRL | OPT));
    rig.swallow(flags_changed(keycode::CONTROL, OPT));
    rig.swallow(flags_changed(keycode::OPTION, 0));
    rig.inputs.latched = true;
    for _ in 0..3 {
        rig.pass(down(keycode::SPACE, CMD));
        rig.pass(up(keycode::SPACE, CMD));
    }
    // Only the view starts it again, with a new generation after a click lifts the latch.
    rig.inputs.generation += 1;
    rig.pass(down(keycode::SPACE, 0));
    rig.inputs.latched = false;
    rig.inputs.generation += 1;
    assert_eq!(rig.swallow(down(keycode::SPACE, 0)).len(), 1);
}

#[test]
fn event_tap_command_or_shift_make_it_no_release_chord() {
    let mut rig = Rig::capturing();
    rig.swallow(flags_changed(keycode::COMMAND, CMD));
    rig.swallow(flags_changed(keycode::CONTROL, CMD | CTRL));
    let out = rig.swallow(flags_changed(keycode::OPTION, CMD | CTRL | OPT));
    assert!(matches!(
        out.as_slice(),
        [TapOutput::Key {
            phase: TapKeyPhase::Down,
            ..
        }]
    ));
    let mut rig = Rig::capturing();
    rig.swallow(flags_changed(keycode::SHIFT, SHIFT));
    rig.swallow(flags_changed(keycode::CONTROL, SHIFT | CTRL));
    let out = rig.swallow(flags_changed(keycode::OPTION, SHIFT | CTRL | OPT));
    assert!(matches!(out.as_slice(), [TapOutput::Key { .. }]));
}

fn scroll_event(location: TapPoint, phase: u8, momentum: u8) -> TapEvent {
    TapEvent {
        kind: TapEventKind::ScrollWheel,
        location,
        scroll: TapScroll {
            point_dx: 0,
            point_dy: -3,
            fixed_dx: 0.0,
            fixed_dy: -2.75,
            continuous: true,
            phase,
            momentum,
        },
        ..TapEvent::default()
    }
}

#[test]
fn event_tap_a_scroll_gesture_belongs_to_where_it_began() {
    let mut rig = Rig::capturing();
    // Began inside, crosses out, then momentum: all of it goes to the viewed Mac.
    let began = scroll_event(INSIDE, 1, 0);
    assert_eq!(
        rig.swallow(began),
        [TapOutput::Scroll {
            location: INSIDE,
            scroll: began.scroll,
            mods: TapModifiers::default(),
        }]
    );
    assert_eq!(rig.swallow(scroll_event(OUTSIDE, 2, 0)).len(), 1);
    assert_eq!(rig.swallow(scroll_event(OUTSIDE, 4, 0)).len(), 1);
    for momentum in [1, 2, 3] {
        assert_eq!(rig.swallow(scroll_event(OUTSIDE, 0, momentum)).len(), 1);
    }
    // Began outside, crosses in, momentum inside: this Mac's, never forwarded.
    rig.pass(scroll_event(OUTSIDE, 128, 0));
    rig.pass(scroll_event(OUTSIDE, 1, 0));
    rig.pass(scroll_event(INSIDE, 2, 0));
    rig.pass(scroll_event(INSIDE, 4, 0));
    rig.pass(scroll_event(INSIDE, 0, 1));
    rig.pass(scroll_event(INSIDE, 0, 3));
    // A wheel turn goes where the pointer is.
    assert_eq!(rig.swallow(scroll_event(INSIDE, 0, 0)).len(), 1);
    rig.pass(scroll_event(OUTSIDE, 0, 0));
}

#[test]
fn event_tap_scroll_phase_events_without_movement_are_sent() {
    let mut rig = Rig::capturing();
    let may_begin = TapEvent {
        scroll: TapScroll {
            phase: 128,
            continuous: true,
            ..TapScroll::default()
        },
        ..scroll_event(INSIDE, 128, 0)
    };
    let out = rig.swallow(may_begin);
    assert!(
        matches!(out.as_slice(), [TapOutput::Scroll { scroll, .. }] if scroll.point_dy == 0 && scroll.phase == 128)
    );
    let cancelled = TapEvent {
        scroll: TapScroll {
            phase: 8,
            continuous: true,
            ..TapScroll::default()
        },
        ..scroll_event(INSIDE, 8, 0)
    };
    assert_eq!(rig.swallow(cancelled).len(), 1);
}

#[test]
fn event_tap_a_gesture_from_before_capture_stays_local() {
    let mut rig = Rig::capturing();
    rig.pass(scroll_event(INSIDE, 2, 0));
    rig.pass(scroll_event(INSIDE, 0, 2));
}

fn dock(phase: i64, axis: i64, progress: f64, location: TapPoint) -> TapEvent {
    TapEvent {
        kind: TapEventKind::DockControl,
        location,
        gesture: TapGesture {
            hid_type: gesture::DOCK_SWIPE,
            axis,
            progress,
            phase,
        },
        ..TapEvent::default()
    }
}

fn companion(phase: i64) -> TapEvent {
    TapEvent {
        kind: TapEventKind::Gesture,
        ..dock(phase, 0, 0.0, INSIDE)
    }
}

#[test]
fn event_tap_a_completed_sideways_swipe_switches_one_space_each_way() {
    for (sign, direction) in [(1.0, SpaceDirection::Right), (-1.0, SpaceDirection::Left)] {
        let mut rig = Rig::capturing();
        let h = gesture::AXIS_HORIZONTAL;
        assert!(
            rig.swallow(dock(gesture::PHASE_BEGAN, h, 0.0, INSIDE))
                .is_empty()
        );
        assert!(rig.swallow(companion(gesture::PHASE_BEGAN)).is_empty());
        assert!(
            rig.swallow(dock(gesture::PHASE_CHANGED, h, sign * 0.4, OUTSIDE))
                .is_empty()
        );
        assert!(
            rig.swallow(dock(gesture::PHASE_CHANGED, h, sign * 0.9, OUTSIDE))
                .is_empty()
        );
        assert_eq!(
            rig.swallow(dock(gesture::PHASE_ENDED, h, sign * 0.9, OUTSIDE)),
            [TapOutput::SwitchSpace {
                direction,
                mods: TapModifiers::default(),
            }],
            "one switch per swipe"
        );
        rig.pass(companion(gesture::PHASE_ENDED));
    }
}

#[test]
fn event_tap_a_cancelled_or_returned_swipe_sends_nothing() {
    let h = gesture::AXIS_HORIZONTAL;
    let mut rig = Rig::capturing();
    rig.swallow(dock(gesture::PHASE_BEGAN, h, 0.0, INSIDE));
    rig.swallow(dock(gesture::PHASE_CHANGED, h, 0.8, INSIDE));
    assert!(
        rig.swallow(dock(gesture::PHASE_CANCELLED, h, 0.8, INSIDE))
            .is_empty()
    );
    rig.swallow(dock(gesture::PHASE_BEGAN, h, 0.0, INSIDE));
    rig.swallow(dock(gesture::PHASE_CHANGED, h, 0.6, INSIDE));
    assert!(
        rig.swallow(dock(gesture::PHASE_ENDED, h, 0.05, INSIDE))
            .is_empty(),
        "swiped back before lifting"
    );
}

#[test]
fn event_tap_vertical_outside_and_unrecognised_gestures_are_left_alone() {
    let mut rig = Rig::capturing();
    let v = gesture::AXIS_VERTICAL;
    for phase in [
        gesture::PHASE_BEGAN,
        gesture::PHASE_CHANGED,
        gesture::PHASE_ENDED,
    ] {
        rig.pass(dock(phase, v, 0.9, INSIDE));
    }
    let h = gesture::AXIS_HORIZONTAL;
    for phase in [
        gesture::PHASE_BEGAN,
        gesture::PHASE_CHANGED,
        gesture::PHASE_ENDED,
    ] {
        rig.pass(dock(phase, h, 0.9, OUTSIDE));
    }
    rig.pass(dock(gesture::PHASE_BEGAN, 0, 0.0, INSIDE));
    let mut pinch = dock(gesture::PHASE_BEGAN, h, 0.9, INSIDE);
    pinch.gesture.hid_type = 8;
    rig.pass(pinch);
    rig.pass(TapEvent {
        kind: TapEventKind::Gesture,
        ..pinch
    });
    // A swipe that began before capture is left alone too.
    let mut rig = Rig::capturing();
    rig.pass(dock(gesture::PHASE_CHANGED, h, 0.9, INSIDE));
    rig.pass(dock(gesture::PHASE_ENDED, h, 0.9, INSIDE));
}

#[test]
fn event_tap_control_reads_without_waiting_for_the_view() {
    let control = TapControl::default();
    control.set_viewport(Some(VIEWPORT));
    let mut cache = None;
    assert_eq!(control.read(&mut cache).viewport, Some(VIEWPORT));
    // While the view holds the viewport, the callback keeps the one it read last.
    let held = control.viewport.lock().unwrap();
    let inputs = control.read(&mut cache);
    assert_eq!(inputs.viewport, Some(VIEWPORT));
    drop(held);
    assert!(!inputs.want);
    control.capture();
    control.capture();
    let inputs = control.read(&mut cache);
    assert!(inputs.want);
    assert_eq!(inputs.generation, 1, "one start, one generation");
    control.stop_capture();
    control.capture();
    assert_eq!(control.read(&mut cache).generation, 2);
    control.block();
    control.forget_held();
    let inputs = control.read(&mut cache);
    assert!(inputs.blocked);
    assert_eq!(inputs.forget, 1);
    control.unlatch();
    assert!(!control.is_latched());
}

#[test]
fn event_tap_permission_picks_the_settings_page() {
    let none = TapPermission::default();
    assert!(none.missing());
    assert_eq!(none.settings_url(), ACCESSIBILITY_SETTINGS_URL);
    let no_listen = TapPermission {
        accessibility: true,
        input_monitoring: false,
    };
    assert!(no_listen.missing());
    assert_eq!(no_listen.settings_url(), INPUT_MONITORING_SETTINGS_URL);
    assert!(
        !TapPermission {
            accessibility: true,
            input_monitoring: true,
        }
        .missing()
    );
}

/// Creates a real tap. macOS allows it only with Accessibility, so it is opt-in:
/// `ORBIT_TEST_EVENT_TAP=1 cargo test -p conn-video event_tap_live -- --ignored`.
#[test]
#[ignore = "needs Accessibility; set ORBIT_TEST_EVENT_TAP=1"]
fn event_tap_live_creation_matches_the_permission() {
    if std::env::var_os("ORBIT_TEST_EVENT_TAP").is_none() {
        return;
    }
    let granted = permission().accessibility;
    let tap = EventTap::start(Arc::new(TapControl::default()), Arc::new(|_| {}));
    eprintln!("accessibility {granted}, tap created {}", tap.is_ok());
}

#[test]
fn event_tap_only_posted_scrolls_take_the_views_own_path() {
    assert!(forwards_gpui_scroll(Some(4242)), "another app posted it");
    assert!(
        !forwards_gpui_scroll(Some(0)),
        "hardware the tap left to this Mac"
    );
    assert!(
        !forwards_gpui_scroll(None),
        "not a scroll AppKit is dispatching"
    );
}

/// The read of a dispatched event's source, on a real `NSEvent` made from a synthetic scroll:
/// no permission needed, and objc2 checks the message encodings in debug builds.
#[cfg(target_os = "macos")]
#[test]
fn event_tap_reads_the_source_of_a_real_scroll_event() {
    use std::ffi::c_void;

    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventCreateScrollWheelEvent2(
            source: *const c_void,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(source: *const c_void, key: u16, down: bool) -> *mut c_void;
        fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }
    let class = AnyClass::get(c"NSEvent").expect("AppKit");
    let source_of = |cg: *mut c_void| {
        // SAFETY: `+eventWithCGEvent:` copies a valid `CGEventRef` into an autoreleased
        // `NSEvent`, alive for this closure.
        let event: *mut AnyObject =
            unsafe { msg_send![class, eventWithCGEvent: cg.cast::<imp::OpaqueCGEvent>()] };
        // SAFETY: a non-null result is a live `NSEvent`.
        let source = unsafe { event.as_ref() }.and_then(imp::scroll_source_of);
        // SAFETY: the event was created here.
        unsafe { CFRelease(cg.cast_const()) };
        source
    };
    // SAFETY: creates synthetic events, never posted.
    let (hardware, posted, key) = unsafe {
        let hardware = CGEventCreateScrollWheelEvent2(std::ptr::null(), 0, 1, -3, 0, 0);
        // A created event carries its creator's process ID; hardware carries 0.
        CGEventSetIntegerValueField(hardware, 41, 0);
        let posted = CGEventCreateScrollWheelEvent2(std::ptr::null(), 0, 1, -3, 0, 0);
        CGEventSetIntegerValueField(posted, 41, 4242);
        let key = CGEventCreateKeyboardEvent(std::ptr::null(), 0x00, true);
        (hardware, posted, key)
    };
    assert_eq!(source_of(hardware), Some(0), "a scroll with no poster");
    assert_eq!(source_of(posted), Some(4242), "a posted scroll");
    assert_eq!(source_of(key), None, "not a scroll");
    assert_eq!(current_scroll_source(), None, "nothing is being dispatched");
}
