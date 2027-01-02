//! The window's pool of Remote Control sessions and the toolbar's device switcher.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use conn_state::PanelOwner;

use super::super::vm_session::{DropProbe, MAX_PARKED_REMOTE_SESSIONS, SessionId};
use super::super::vm_stream::PARK_TIMEOUT;
use super::super::workspace::WorkspaceMenu;
use super::*;

const PARK: Duration = PARK_TIMEOUT;

type Sent = Rc<RefCell<Vec<ScreenClientMessage>>>;

fn owner(environment: &str, thread: &str) -> Option<PanelOwner> {
    Some(PanelOwner::new(environment, thread))
}

fn candidate(rt: &tokio::runtime::Runtime, id: i64) -> crate::ScreenCandidate {
    let mut vm = vm_candidate(rt);
    vm.instance_id = id;
    vm.label = format!("mac-{id}");
    vm
}

/// A visible panel of thread `env-a/a` whose list holds the VMs 1 to `count`.
fn pool_panel(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
    count: i64,
) -> (AnyWindowHandle, Entity<DevicePanel>) {
    let (window, panel) = mount_wide(cx, 420.0);
    let list: Vec<_> = (1..=count).map(|id| candidate(rt, id)).collect();
    cx.update(|cx| panel.update(cx, |p, cx| p.set_screen_candidates(list, cx)));
    view(cx, &panel, owner("env-a", "a"), true, true);
    (window, panel)
}

fn render(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .expect("window");
    cx.run_until_parked();
}

/// Gives the shown session a connected socket that asked for the laid-out viewport's size.
/// What it sends goes to the returned list alone.
fn connect(cx: &mut TestAppContext, window: AnyWindowHandle, panel: &Entity<DevicePanel>) -> Sent {
    as_connected(cx, panel, true);
    render(cx, window);
    let log = Sent::default();
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.vm_session_mut().stream.as_mut().expect("stream").sent = Some(log.clone());
            p.vm_viewport_resized(cx);
            assert!(p.vm_session().requested_size.is_some(), "laid out");
        })
    });
    log.take();
    log
}

/// Opens VM `id` in the shown thread and connects it.
fn open(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
    rt: &tokio::runtime::Runtime,
    id: i64,
) -> Sent {
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |p, cx| p.vm_open(candidate(rt, id), window, cx));
    })
    .expect("window");
    connect(cx, window, panel)
}

/// What the device switcher's row for `key` does.
fn switch(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    panel: &Entity<DevicePanel>,
    key: &str,
) {
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |p, cx| p.vm_switch(&key.to_owned(), window, cx));
    })
    .expect("window");
}

fn wait(cx: &TestAppContext, time: Duration) {
    advance(cx, u64::try_from(time.as_millis()).expect("millis"));
}

fn running(key: &str, parked: bool) -> (String, bool) {
    (key.to_owned(), parked)
}

/// The generation of `key`'s newest connection.
fn generation(cx: &TestAppContext, panel: &Entity<DevicePanel>, key: &str) -> u64 {
    cx.read(|cx| panel.read(cx).vm.sessions[key].stream_gen)
}

const PARKED: [ScreenClientMessage; 2] =
    [ScreenClientMessage::ReleaseAll, ScreenClientMessage::Pause];

#[gpui_kit::test]
fn vm_pool_two_threads_share_a_targets_live_session(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 2);
    let log = open(cx, window, &panel, &rt, 1);
    let first = generation(cx, &panel, "1");

    // Thread B opens the same target from its list: it resumes the parked session.
    view(cx, &panel, owner("env-a", "b"), true, true);
    assert_eq!(log.take(), PARKED);
    cx.update_window(window, |_, window, cx| {
        panel.update(cx, |p, cx| p.vm_open(candidate(&rt, 1), window, cx));
    })
    .expect("window");
    assert_eq!(log.take(), [ScreenClientMessage::Resume]);

    // From then on both threads show it: a switch neither parks nor reconnects it, and input
    // needs no new frame.
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_shown_painted(1, cx)));
    view(cx, &panel, owner("env-a", "a"), true, true);
    assert!(log.take().is_empty(), "the live session goes on");
    assert_eq!(cx.read(|cx| panel.read(cx).vm_epoch()), Some(1));
    assert_eq!(pool(cx, &panel), [running("1", false)]);
    assert_eq!(generation(cx, &panel, "1"), first, "one connection");
}

#[gpui_kit::test]
fn vm_pool_keeps_selections_apart_by_environment_and_forgets_deleted_threads(
    cx: &mut TestAppContext,
) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 2);
    let selected = |cx: &TestAppContext| cx.read(|cx| panel.read(cx).vm.selected_key().cloned());
    open(cx, window, &panel, &rt, 1);
    view(cx, &panel, owner("env-b", "a"), true, true);
    assert_eq!(selected(cx), None, "the same thread id elsewhere");
    open(cx, window, &panel, &rt, 2);

    let forget = |cx: &mut TestAppContext, environment: &str| {
        let deleted = PanelOwner::new(environment, "a");
        cx.update(|cx| panel.update(cx, |p, cx| p.forget_owner(&deleted, cx)));
    };
    forget(cx, "env-a");
    assert_eq!(selected(cx).as_deref(), Some("2"), "only that owner's");
    view(cx, &panel, owner("env-a", "a"), true, true);
    assert_eq!(selected(cx), None, "the deleted thread's screen is gone");
    view(cx, &panel, owner("env-b", "a"), true, true);
    forget(cx, "env-b");
    assert_eq!(selected(cx), None, "the shown thread's screen closes");
    assert_eq!(
        pool(cx, &panel),
        [running("1", true), running("2", true)],
        "the sessions wait out their park"
    );
}

#[gpui_kit::test]
fn vm_pool_switching_parks_each_target_on_its_own_timer(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 3);
    let one = open(cx, window, &panel, &rt, 1);
    let first = generation(cx, &panel, "1");
    switch(cx, window, &panel, "2");
    assert_eq!(one.take(), PARKED);
    let two = connect(cx, window, &panel);
    wait(cx, Duration::from_mins(3));
    switch(cx, window, &panel, "3");
    assert_eq!(two.take(), PARKED);
    let three = connect(cx, window, &panel);

    // Back on 1 within its five minutes: same connection, and its timer is off.
    switch(cx, window, &panel, "1");
    assert_eq!(one.take(), [ScreenClientMessage::Resume]);
    assert_eq!(three.take(), PARKED);
    assert_eq!(generation(cx, &panel, "1"), first);
    assert_eq!(
        cx.read(|cx| panel.read(cx).vm_epoch()),
        None,
        "input waits for a fresh frame"
    );
    wait(cx, PARK - Duration::from_secs(1));
    assert_eq!(
        pool(cx, &panel).len(),
        3,
        "2 and 3 parked together; 1's timer is cancelled"
    );
    wait(cx, Duration::from_secs(2));
    assert_eq!(pool(cx, &panel), [running("1", false)]);
    assert!(one.take().is_empty(), "the shown session never noticed");

    // An expired target connects again when it shows.
    switch(cx, window, &panel, "2");
    assert_eq!(pool(cx, &panel), [running("1", true), running("2", false)]);
}

/// A screen whose park ended connects again when it shows, but not by itself after the Hub refused this device. The
/// user's own Reconnect still does.
#[gpui_kit::test]
fn an_expired_screen_waits_for_the_user_once_the_hub_refused(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 1);
    open(cx, window, &panel, &rt, 1);
    show(cx, &panel, false);
    wait(cx, PARK + Duration::from_secs(1));
    assert_eq!(pool(cx, &panel), []);
    let before = generation(cx, &panel, "1");
    cx.update(|cx| panel.update(cx, |p, _| p.hub.fleet.refused = true));
    show(cx, &panel, true);
    show(cx, &panel, true);
    assert_eq!(pool(cx, &panel), [], "no new connection");
    assert_eq!(generation(cx, &panel, "1"), before);
    assert!(cx.read(|cx| panel.read(cx).vm_session().ended()));

    cx.update(|cx| panel.update(cx, |p, cx| p.vm_reconnect(cx)));
    assert_eq!(pool(cx, &panel), [running("1", false)]);
}

/// A screen that comes back to the list connects by itself, but not once the Hub refused this device.
#[gpui_kit::test]
fn a_screen_that_returns_waits_for_the_user_once_the_hub_refused(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 1);
    open(cx, window, &panel, &rt, 1);
    let returns = |cx: &mut TestAppContext, refused: bool| {
        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.hub.fleet.refused = refused;
                let away = std::collections::HashMap::from([("1".to_owned(), "away".to_owned())]);
                p.set_screens(Vec::new(), &away, cx);
                let back = crate::vm_stream::ScreenTarget::from(candidate(&rt, 1));
                p.set_screens(vec![back], &std::collections::HashMap::new(), cx);
            });
        });
        pool(cx, &panel)
    };
    assert_eq!(returns(cx, false), [running("1", false)]);
    assert_eq!(returns(cx, true), []);
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_reconnect(cx)));
    assert_eq!(pool(cx, &panel), [running("1", false)]);
}

/// The panel at the width the shell gives it, as the right panel's saved widths do.
struct Shell {
    panel: Entity<DevicePanel>,
    width: f32,
}

impl gpui_kit::Render for Shell {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        _cx: &mut gpui_kit::Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        use gpui_kit::prelude::*;
        gpui_kit::div()
            .h_full()
            .w(px(self.width))
            .child(self.panel.clone())
    }
}

/// [`pool_panel`] in a [`Shell`] `width` points wide.
fn shell_panel(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
    width: f32,
) -> (AnyWindowHandle, Entity<Shell>, Entity<DevicePanel>) {
    let (window, shell) = cx.update(|cx| {
        gpui_kit::init(cx);
        let theme = conn_theme::theme_by_id("dark-ocean").expect("built-in theme");
        let tokens = Tokens::derive(&theme);
        apply_kit_theme(&tokens, cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Point::default(),
                size(px(1400.0), px(900.0)),
            ))),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            window.activate_window();
            let panel = cx.new(|cx| DevicePanel::new(tokens, Default::default(), window, cx));
            cx.new(|_| Shell { panel, width })
        })
        .expect("window opens")
    });
    let panel = cx.read(|cx| shell.read(cx).panel.clone());
    let list = vec![candidate(rt, 1), candidate(rt, 2)];
    cx.update(|cx| panel.update(cx, |p, cx| p.set_screen_candidates(list, cx)));
    view(cx, &panel, owner("env-a", "a"), true, true);
    (window, shell, panel)
}

/// The logical widths of the `configure`s in `messages`; `None` for one that asks for no size.
fn widths(messages: &[ScreenClientMessage]) -> Vec<Option<u32>> {
    messages
        .iter()
        .filter_map(|message| match message {
            ScreenClientMessage::Configure { logical_width, .. } => Some(*logical_width),
            _ => None,
        })
        .collect()
}

/// Two threads with panels of different widths, each on its own Mac: a direct switch resumes
/// the incoming Mac at its own panel's width, never at the one left behind.
#[gpui_kit::test]
fn vm_pool_a_thread_switch_sizes_the_resumed_mac_to_its_own_panel(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, shell, panel) = shell_panel(cx, &rt, 700.);
    let (a, b) = (owner("env-a", "a"), owner("env-a", "b"));
    // The shell changes thread and width in one step, before anything is laid out.
    let go = |cx: &mut TestAppContext, owner: &Option<PanelOwner>, width: f32| {
        cx.update(|cx| {
            shell.update(cx, |shell, cx| {
                shell.width = width;
                cx.notify();
            });
            panel.update(cx, |p, cx| {
                let view = crate::DeviceView {
                    owner: owner.clone(),
                    shown: true,
                    uncovered: true,
                };
                p.set_view(view, cx);
            });
        });
        render(cx, window);
    };
    let one = open(cx, window, &panel, &rt, 1);
    go(cx, &b, 1000.);
    let two = open(cx, window, &panel, &rt, 2);
    one.take();
    let asked = |cx: &TestAppContext, key: &str| {
        cx.read(|cx| panel.read(cx).vm.sessions[key].requested_size.map(|s| s.0))
    };
    assert_eq!((asked(cx, "1"), asked(cx, "2")), (Some(700), Some(1000)));

    // Back to each panel at the width it had: no `configure` at all, now or later.
    go(cx, &a, 700.);
    wait(cx, Duration::from_secs(1));
    assert_eq!(one.take(), [ScreenClientMessage::Resume]);
    two.take();
    go(cx, &b, 1000.);
    wait(cx, Duration::from_secs(1));
    assert_eq!(two.take(), [ScreenClientMessage::Resume]);
    one.take();

    // Thread A's panel is 800 points wide now: one `configure`, for that, with no debounce.
    go(cx, &a, 800.);
    let resumed = one.take();
    assert_eq!(resumed[0], ScreenClientMessage::Resume);
    assert_eq!(widths(&resumed), [Some(800)], "before any time passes");
    // Only the layout that follows the resume skips the debounce.
    go(cx, &a, 900.);
    assert!(one.take().is_empty(), "a later resize waits");
    wait(cx, Duration::from_secs(1));
    assert_eq!(widths(&one.take()), [Some(900)]);
}

/// Every target is sized to the panel as it is when it resumes, without a mode to choose.
#[gpui_kit::test]
fn vm_pool_resume_sizes_each_mac_to_the_current_panel(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, shell, panel) = shell_panel(cx, &rt, 700.);
    let resize = |cx: &mut TestAppContext, width: f32| {
        cx.update(|cx| {
            shell.update(cx, |shell, cx| {
                shell.width = width;
                cx.notify();
            })
        });
        render(cx, window);
    };
    let first = open(cx, window, &panel, &rt, 1);
    let second = open(cx, window, &panel, &rt, 2);
    first.take();

    // The panel grew while the first target was parked.
    resize(cx, 800.);
    switch(cx, window, &panel, "1");
    render(cx, window);
    let resumed = first.take();
    assert_eq!(resumed[0], ScreenClientMessage::Resume);
    assert_eq!(widths(&resumed), [Some(800)], "without the debounce");
    assert_eq!(
        cx.read(|cx| panel.read(cx).vm_epoch()),
        None,
        "input waits for a picture of the new size"
    );
    second.take();
    resize(cx, 900.);
    switch(cx, window, &panel, "2");
    render(cx, window);
    let resumed = second.take();
    assert_eq!(resumed[0], ScreenClientMessage::Resume);
    assert_eq!(widths(&resumed), [Some(900)]);
    wait(cx, Duration::from_secs(1));
    assert!(second.take().is_empty(), "asked once");

    // Resized while the panel is hidden.
    switch(cx, window, &panel, "1");
    render(cx, window);
    view(cx, &panel, owner("env-a", "a"), false, true);
    first.take();
    resize(cx, 1000.);
    view(cx, &panel, owner("env-a", "a"), true, true);
    render(cx, window);
    let resumed = first.take();
    assert_eq!(resumed[0], ScreenClientMessage::Resume);
    assert_eq!(widths(&resumed), [Some(1000)]);
}

/// A size the display did not take is fitted, with the reason, and the reason's own coming and going asks for nothing.
/// It bars no size either: back from another one, the first is asked for again, by a layout and by a resume.
#[gpui_kit::test]
fn vm_pool_a_failed_size_never_loops_and_is_asked_for_again_later(cx: &mut TestAppContext) {
    use conn_client::screen::ScreenDisplayMode::{Dynamic, Fixed};
    let rt = idle_runtime();
    let (window, shell, panel) = shell_panel(cx, &rt, 700.);
    let resize = |cx: &mut TestAppContext, width: f32| {
        cx.update(|cx| {
            shell.update(cx, |shell, cx| {
                shell.width = width;
                cx.notify();
            })
        });
        render(cx, window);
    };
    let why = "the display did not settle (virtual_display_failed)";
    let told = |cx: &mut TestAppContext| labels(cx, window).iter().any(|label| label == why);
    let settle = |cx: &mut TestAppContext| {
        render(cx, window);
        wait(cx, Duration::from_secs(5));
        render(cx, window);
        wait(cx, Duration::from_secs(5));
    };
    let log = open(cx, window, &panel, &rt, 1);
    let mut epoch = 1;
    let mut answer = |cx: &mut TestAppContext, works: bool| {
        epoch += 1;
        if !works {
            let error = VmEvent::ServerError {
                code: super::super::vm_stream::RESIZE_FAILED.to_owned(),
                message: "the display did not settle".to_owned(),
            };
            vm_event(cx, &panel, error);
        }
        let mode = if works { Dynamic } else { Fixed };
        vm_event(cx, &panel, VmEvent::Config(vm_config(epoch, Some(mode))));
    };
    let viewport = |cx: &TestAppContext| {
        cx.read(|cx| {
            panel
                .read(cx)
                .vm
                .viewport
                .get()
                .expect("viewport")
                .size
                .height
        })
    };

    for resumes in [false, true] {
        let whole = viewport(cx);
        answer(cx, false);
        settle(cx);
        assert!(told(cx));
        assert!(viewport(cx) + px(20.) < whole, "the notice takes its place");
        assert!(log.take().is_empty(), "and asks for no size");

        resize(cx, 1000.);
        wait(cx, Duration::from_millis(200));
        assert_eq!(widths(&log.take()), [Some(1000)]);
        answer(cx, true);
        settle(cx);
        assert!(!told(cx));
        assert_eq!(viewport(cx), whole);
        assert!(log.take().is_empty(), "nor does its going");

        if resumes {
            view(cx, &panel, owner("env-a", "a"), false, true);
            log.take();
            resize(cx, 700.);
            view(cx, &panel, owner("env-a", "a"), true, true);
            render(cx, window);
            let resumed = log.take();
            assert_eq!(resumed[0], ScreenClientMessage::Resume);
            assert_eq!(widths(&resumed), [Some(700)], "at once");
        } else {
            resize(cx, 700.);
            wait(cx, Duration::from_millis(199));
            assert!(log.take().is_empty(), "debounced");
            wait(cx, Duration::from_millis(1));
            assert_eq!(widths(&log.take()), [Some(700)]);
        }
        settle(cx);
        assert!(log.take().is_empty(), "once");
    }
}

/// A helper that names no mode is asked once for each size the panel gets, and stays fitted.
#[gpui_kit::test]
fn vm_pool_a_mac_that_cannot_resize_is_asked_once_for_each_panel_size(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, shell, panel) = shell_panel(cx, &rt, 700.);
    let log = open(cx, window, &panel, &rt, 1);
    for (epoch, width) in [(2, 1000_u16), (3, 700)] {
        vm_event(cx, &panel, VmEvent::Config(vm_config(epoch, None)));
        render(cx, window);
        wait(cx, Duration::from_secs(5));
        assert!(
            log.take().is_empty(),
            "the answer and its notice ask nothing"
        );
        let fitted = super::super::vm_session::CANNOT_RESIZE;
        assert!(labels(cx, window).iter().any(|label| label == fitted));
        cx.update(|cx| {
            shell.update(cx, |shell, cx| {
                shell.width = f32::from(width);
                cx.notify();
            })
        });
        render(cx, window);
        wait(cx, Duration::from_secs(5));
        assert_eq!(widths(&log.take()), [Some(u32::from(width))]);
    }
}

/// A clipboard read sent before a park is still answered after the resume, on the same socket.
/// Its reply is the cancelled Copy's, never the next one's.
#[gpui_kit::test]
fn vm_pool_a_cancelled_copys_late_reply_never_reaches_the_clipboard(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 2);
    let log = open(cx, window, &panel, &rt, 1);
    let id = cx.read(|cx| panel.read(cx).vm.sessions["1"].id());
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("local".into())));
    let clipboard = |cx: &mut TestAppContext| {
        cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .expect("text")
    };
    let copy = |cx: &mut TestAppContext| {
        cx.update(|cx| panel.update(cx, |p, cx| p.vm_schedule_copy(cx)));
        wait(cx, Duration::from_millis(300));
        assert!(log.take().contains(&ScreenClientMessage::GetClipboard));
    };
    let deliver = |cx: &mut TestAppContext, event: VmEvent| {
        cx.update(|cx| panel.update(cx, |p, cx| assert!(p.vm_session_event(&id, event, cx))));
    };
    let reply = |text: &str| VmEvent::Clipboard(text.to_owned());

    copy(cx);
    switch(cx, window, &panel, "2");
    switch(cx, window, &panel, "1");
    log.take();
    copy(cx);
    deliver(cx, reply("cancelled"));
    assert_eq!(clipboard(cx), "local", "the parked Copy's reply");
    deliver(cx, reply("second"));
    assert_eq!(clipboard(cx), "second", "the Copy made since");

    // A read that timed out keeps its place the same way.
    copy(cx);
    wait(cx, Duration::from_secs(4));
    copy(cx);
    deliver(cx, reply("timed out"));
    assert_eq!(clipboard(cx), "second");
    deliver(cx, reply("fourth"));
    assert_eq!(clipboard(cx), "fourth");

    // One the server turned away gets no reply, so it keeps no place.
    copy(cx);
    deliver(
        cx,
        VmEvent::ServerError {
            code: "clipboard_busy".to_owned(),
            message: "busy".to_owned(),
        },
    );
    copy(cx);
    deliver(cx, reply("sixth"));
    assert_eq!(clipboard(cx), "sixth");
}

#[gpui_kit::test]
fn vm_pool_parks_six_besides_the_shown_one_and_evicts_the_least_recently_used(
    cx: &mut TestAppContext,
) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 9);
    for id in 1..=7 {
        open(cx, window, &panel, &rt, id);
        wait(cx, Duration::from_secs(1));
    }
    let parked = |cx: &TestAppContext| -> Vec<String> {
        pool(cx, &panel)
            .into_iter()
            .filter_map(|(key, parked)| parked.then_some(key))
            .collect()
    };
    assert_eq!(MAX_PARKED_REMOTE_SESSIONS, 6);
    assert_eq!(parked(cx), ["1", "2", "3", "4", "5", "6"]);

    // A full pool: returning to the oldest swaps places with the shown one, evicting nothing.
    switch(cx, window, &panel, "1");
    assert_eq!(parked(cx), ["2", "3", "4", "5", "6", "7"]);
    // Used again, 1 is no longer the oldest: 2 goes.
    open(cx, window, &panel, &rt, 8);
    assert_eq!(parked(cx), ["1", "3", "4", "5", "6", "7"]);
    open(cx, window, &panel, &rt, 9);
    assert_eq!(parked(cx), ["1", "4", "5", "6", "7", "8"]);

    // The evicted target connects again by itself when shown.
    switch(cx, window, &panel, "2");
    assert!(pool(cx, &panel).contains(&running("2", false)));
    // Every timer runs out on its own; only the shown one is left.
    connect(cx, window, &panel);
    wait(cx, PARK + Duration::from_secs(1));
    assert_eq!(pool(cx, &panel), [running("2", false)]);
}

#[gpui_kit::test]
fn vm_pool_only_expiry_and_eviction_reconnect_by_themselves(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 2);
    let (a, b) = (owner("env-a", "a"), owner("env-a", "b"));
    open(cx, window, &panel, &rt, 1);
    view(cx, &panel, b.clone(), true, true);
    let shared = open(cx, window, &panel, &rt, 1);
    view(cx, &panel, b.clone(), false, true);
    wait(cx, PARK + Duration::from_secs(1));
    assert!(pool(cx, &panel).is_empty(), "expired");
    view(cx, &panel, a.clone(), false, true);
    assert!(pool(cx, &panel).is_empty(), "a hidden tab connects nothing");
    view(cx, &panel, a.clone(), true, true);
    assert_eq!(pool(cx, &panel), [running("1", false)], "shown, it does");
    drop(shared);

    // Disconnect in thread A closes 1 alone and leaves thread B's screen to the user.
    let one = connect(cx, window, &panel);
    let two = open(cx, window, &panel, &rt, 2);
    one.take();
    switch(cx, window, &panel, "1");
    two.take();
    one.take();
    cx.update_window(window, |_, w, cx| w.click("vm-disconnect", cx))
        .expect("window");
    assert_eq!(one.take(), [ScreenClientMessage::ReleaseAll]);
    assert!(two.take().is_empty(), "2's park goes on");
    assert_eq!(pool(cx, &panel), [running("2", true)]);
    assert!(cx.read(|cx| panel.read(cx).vm.selected_key().is_none()));

    let refused = |cx: &mut TestAppContext, why: &str| {
        view(cx, &panel, a.clone(), true, true);
        view(cx, &panel, b.clone(), true, true);
        assert!(
            !pool(cx, &panel).iter().any(|(key, _)| key == "1"),
            "{why}: no reconnect"
        );
        assert!(labels(cx, window).iter().any(|l| l == "Reconnect"), "{why}");
        cx.update_window(window, |_, w, cx| w.click("vm-reconnect", cx))
            .expect("window");
        assert!(pool(cx, &panel).contains(&running("1", false)), "{why}");
        connect(cx, window, &panel);
    };
    refused(cx, "Disconnect");
    // The socket of the parked target closes: 4401 and 4409.
    for why in ["access revoked", "taken over by another viewer"] {
        view(cx, &panel, a.clone(), true, true);
        let ended = VmEvent::Status(VmStatus::Disconnected(why.to_owned()));
        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                let id = p.vm.sessions["1"].id();
                assert!(p.vm_session_event(&id, ended, cx));
            })
        });
        refused(cx, why);
    }
}

#[gpui_kit::test]
fn vm_pool_stale_callbacks_change_nothing(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 2);
    let log = open(cx, window, &panel, &rt, 1);
    let first = cx.read(|cx| panel.read(cx).vm.sessions["1"].id());
    let park = |cx: &TestAppContext| {
        cx.read(|cx| {
            let session = &panel.read(cx).vm.sessions["1"];
            let timer = session.park_timer.as_ref().expect("parked");
            SessionId {
                key: "1".to_owned(),
                generation: timer.generation,
            }
        })
    };
    // A resize and a Copy are waiting as the target parks, and it is back before either is due.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let mut bounds = p.vm.viewport.get().expect("viewport");
            bounds.size.width += px(100.);
            p.vm.viewport.set(Some(bounds));
            p.vm_viewport_resized(cx);
            p.vm_schedule_copy(cx);
        })
    });
    switch(cx, window, &panel, "2");
    let old_park = park(cx);
    switch(cx, window, &panel, "1");
    log.take();
    wait(cx, Duration::from_secs(1));
    assert!(log.take().is_empty(), "neither the resize nor the Copy");

    // Parked again: the first park's expiry is not this one's.
    switch(cx, window, &panel, "2");
    let new_park = park(cx);
    assert!(new_park.generation > old_park.generation);
    let expire = |cx: &mut TestAppContext, park: &SessionId| {
        cx.update(|cx| panel.update(cx, |p, cx| p.vm_park_expired(park, cx)));
    };
    expire(cx, &old_park);
    assert!(pool(cx, &panel).contains(&running("1", true)));
    expire(cx, &new_park);
    assert!(!pool(cx, &panel).iter().any(|(key, _)| key == "1"));

    // Reopened: the closed connection's events, paint and Copy answer reach nothing.
    let deliver = |cx: &mut TestAppContext, id: &SessionId, event: VmEvent| {
        cx.update(|cx| panel.update(cx, |p, cx| p.vm_session_event(id, event, cx)))
    };
    let gone = || VmEvent::Status(VmStatus::Disconnected("late".to_owned()));
    assert!(!deliver(cx, &first, gone()), "while closed");
    switch(cx, window, &panel, "1");
    let log = connect(cx, window, &panel);
    assert!(generation(cx, &panel, "1") > first.generation);
    assert!(!deliver(cx, &first, gone()), "after it reopened");
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let read = p.vm_session_mut().copy_sent();
            assert!(!p.vm_session_event(&first, VmEvent::Clipboard("late".into()), cx));
            assert_eq!(p.vm_session().copy_pending, Some(read));
            p.vm_session_mut().frame_epoch = None;
            p.vm_painted(&first, 1, 0, cx);
            assert_eq!(p.vm_epoch(), None, "an older connection's paint");
            // A frame of the other target, at the same epoch and relay generation.
            let other = p.vm.sessions["2"].id();
            p.vm_painted(&other, 1, 0, cx);
            assert_eq!(p.vm_epoch(), None, "another target's paint");
            p.vm_shown_painted(0, cx);
            assert_eq!(p.vm_epoch(), Some(1));
        })
    });
    assert!(log.take().is_empty());
    assert!(pool(cx, &panel).contains(&running("1", false)));
}

#[gpui_kit::test]
fn vm_pool_drops_the_tasks_before_it_stops_a_session(cx: &mut TestAppContext) {
    type End<'a> = (&'a str, &'a dyn Fn(&mut TestAppContext));
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 9);
    let order = Rc::new(RefCell::new(Vec::new()));
    let log = open(cx, window, &panel, &rt, 1);
    let expire = |cx: &mut TestAppContext| {
        view(cx, &panel, owner("env-a", "a"), false, true);
        wait(cx, PARK + Duration::from_secs(1));
        view(cx, &panel, owner("env-a", "a"), true, true);
    };
    let evict = |cx: &mut TestAppContext| {
        for id in 2..=8 {
            open(cx, window, &panel, &rt, id);
        }
    };
    let disconnect =
        |cx: &mut TestAppContext| cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    let remove = |cx: &mut TestAppContext| {
        let left = vec![candidate(&rt, 2)];
        cx.update(|cx| panel.update(cx, |p, cx| p.set_screen_candidates(left, cx)));
    };
    let teardown = |cx: &mut TestAppContext| {
        cx.update(|cx| panel.update(cx, |p, _| p.vm.shutdown()));
    };
    drop(log);
    let ends: [End<'_>; 5] = [
        ("expiry", &expire),
        ("eviction", &evict),
        ("disconnect", &disconnect),
        ("removal", &remove),
        ("teardown", &teardown),
    ];
    for (why, end) in ends {
        let log = open(cx, window, &panel, &rt, 1);
        cx.update(|cx| {
            panel.update(cx, |p, _| {
                let (order, log) = (order.clone(), log.clone());
                // At its drop the stop has not run: it would have sent `release_all` last.
                p.vm_session_mut().stream_tasks._probe = Some(DropProbe(Box::new(move || {
                    let releases = log
                        .borrow()
                        .iter()
                        .filter(|m| **m == ScreenClientMessage::ReleaseAll)
                        .count();
                    order.borrow_mut().push(releases);
                })));
            })
        });
        end(cx);
        let at_drop = order.take();
        let releases = log
            .take()
            .into_iter()
            .filter(|m| *m == ScreenClientMessage::ReleaseAll)
            .count();
        assert_eq!(at_drop.len(), 1, "{why}: dropped once");
        assert_eq!(at_drop[0] + 1, releases, "{why}: then stopped");
    }
}

/// A session's own event task delivers its end, which drops that task while it runs.
#[gpui_kit::test]
fn vm_pool_a_session_ended_by_its_own_event_task_leaves_the_others(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 2);
    open(cx, window, &panel, &rt, 1);
    open(cx, window, &panel, &rt, 2);
    let after = Rc::new(std::cell::Cell::new(false));
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            let id = p.vm.sessions["1"].id();
            let reached = after.clone();
            let task = cx.spawn(async move |this, cx| {
                let ended = VmEvent::Status(VmStatus::Disconnected("taken over".to_owned()));
                let _ = this.update(cx, |p, cx| p.vm_session_event(&id, ended, cx));
                cx.background_executor()
                    .timer(Duration::from_millis(1))
                    .await;
                reached.set(true);
            });
            let session = p.vm.sessions.get_mut("1").expect("session");
            session.stream_tasks._tasks.push(task);
        })
    });
    wait(cx, Duration::from_secs(1));
    assert!(!after.get(), "the task ended with its session");
    assert_eq!(pool(cx, &panel), [running("2", false)]);
    assert!(cx.read(|cx| panel.read(cx).vm.sessions["1"].ended()));
}

#[gpui_kit::test]
fn vm_switcher_lists_every_target_and_switches_in_one_click(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 3);
    let one = open(cx, window, &panel, &rt, 1);
    let two = open(cx, window, &panel, &rt, 2);
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.click(id, cx);
            w.render_frame(cx);
        })
        .expect("window");
    };
    let is_open = |cx: &TestAppContext| {
        cx.read(|cx| panel.read(cx).workspace_menu == Some(WorkspaceMenu::RemoteTarget))
    };
    one.take();
    two.take();

    click(cx, "vm-name");
    assert!(is_open(cx));
    let listed = labels(cx, window);
    for row in ["mac-1, Parked", "mac-3"] {
        assert!(listed.iter().any(|l| l == row), "{row}: {listed:?}");
    }
    assert_eq!(
        listed.iter().filter(|l| *l == "mac-2").count(),
        2,
        "the trigger and the shown target's row"
    );
    cx.update_window(window, |_, w, _| {
        let elements = w.elements();
        let bounds = |label: &str| {
            let element = elements.iter().find(|e| e.label() == Some(label));
            element.expect("listed").bounds()
        };
        let menu = bounds("mac-1, Parked");
        assert!(
            menu.top() > bounds("Disconnect").bottom(),
            "below the toolbar's pill"
        );
        assert!(menu.right() <= px(420.), "inside the panel");
    })
    .expect("window");

    // The shown target: only the menu closes.
    click(cx, "vm-switch-2");
    assert!(!is_open(cx));
    assert!(one.take().is_empty() && two.take().is_empty());

    click(cx, "vm-name");
    click(cx, "vm-switch-1");
    assert!(!is_open(cx));
    assert_eq!(two.take(), PARKED);
    assert_eq!(one.take(), [ScreenClientMessage::Resume]);
    assert_eq!(pool(cx, &panel), [running("1", false), running("2", true)]);

    // The name toggles; a press on the desktop closes the menu and does not reach the VM.
    click(cx, "vm-name");
    click(cx, "vm-name");
    assert!(!is_open(cx), "a second click closes it");
    cx.update(|cx| panel.update(cx, |p, cx| p.vm_shown_painted(1, cx)));
    click(cx, "vm-name");
    let viewport = cx.read(|cx| panel.read(cx).vm.viewport.get().expect("viewport"));
    let corner = viewport.bottom_right() - gpui_kit::point(px(20.), px(20.));
    gpui_kit::VisualTestContext::from_window(window, cx)
        .simulate_click(corner, gpui_kit::Modifiers::default());
    assert!(!is_open(cx), "a click outside closes it");
    assert!(
        !one.take().iter().any(|m| matches!(
            m,
            ScreenClientMessage::Pointer {
                kind: conn_client::screen::PointerKind::Down,
                ..
            }
        )),
        "that click stays here"
    );

    // A thread switch closes it, also to the same thread id on another environment.
    click(cx, "vm-name");
    view(cx, &panel, owner("env-b", "a"), true, true);
    assert!(!is_open(cx));
    assert!(
        !labels(cx, window).iter().any(|l| l == "mac-1, Parked"),
        "the list has no switcher"
    );
}

#[gpui_kit::test]
fn vm_switcher_with_one_target_lists_it_and_closes_when_it_leaves(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = pool_panel(cx, &rt, 1);
    let log = open(cx, window, &panel, &rt, 1);
    cx.update_window(window, |_, w, cx| {
        w.click("vm-name", cx);
        w.render_frame(cx);
        w.click("vm-switch-1", cx);
        w.click("vm-name", cx);
    })
    .expect("window");
    assert!(log.take().is_empty(), "its only row changes nothing");
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            assert_eq!(p.workspace_menu, Some(WorkspaceMenu::RemoteTarget));
            p.set_screen_candidates(Vec::<crate::ScreenCandidate>::new(), cx);
            assert_eq!(p.workspace_menu, None, "no targets, no menu");
            assert!(p.vm.sessions.is_empty() && p.vm.selected_key().is_none());
        })
    });
}
