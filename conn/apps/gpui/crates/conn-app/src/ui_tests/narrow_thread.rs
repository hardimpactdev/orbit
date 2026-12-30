//! A thread beside a wide right panel. At 360px or less it has 16px sides instead of 48px, the
//! header leaves out the project name and the composer the effort word, and everything it shows
//! stays inside it down to the 280px the seam allows.

use conn_state::{ItemStatus, ThreadState, TimelineEntry};
use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Bounds, Entity, Pixels, TestAppContext};

use crate::app::ConnMacApp;
use crate::chat::ChatWidth;

use super::{
    TEST_WINDOW_HEIGHT, TEST_WINDOW_WIDTH, linked_mini_shell, mount_app, server_config_of,
};

const LONG_TITLE: &str =
    "Let the thread shrink beside a wide right panel without the title running into the controls";
/// The edge of the thread's card, which its content starts inside.
const EDGE_PX: f32 = crate::shell::CARD_EDGE_PX;
/// The default sidebar and the two 4px gaps beside the chat.
const BESIDE_CHAT_PX: f32 = conn_state::SIDEBAR_DEFAULT_WIDTH + 8.0;

fn long_thread() -> ThreadState {
    let mut thread = ThreadState::new("thread-mini");
    thread.synchronized = true;
    thread.entries = vec![
        TimelineEntry::User {
            id: "u-1".to_owned(),
            text: "Wrap this: an_identifier_far_longer_than_any_narrow_thread_is_wide_without_breaks"
                .to_owned(),
            created_by_agent: false,
            sender: None,
            created_at: Some("2026-11-22T15:00:00.000Z".to_owned()),
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some("run-1".to_owned()),
        },
        TimelineEntry::Assistant {
            id: "a-1".to_owned(),
            markdown: "Long words wrap: `conn_state::layout::CHAT_BESIDE_PANEL_MIN_WIDTH`.\n\n\
                ```rust\nlet max = conn_state::right_panel_max_width(viewport_w, beside_chat_and_panel);\n```\n"
                .to_owned(),
            streaming: false,
            created_at: Some("2026-11-22T15:01:00.000Z".to_owned()),
            run_id: Some("run-1".to_owned()),
            status: ItemStatus::Completed,
        },
        // A second prompt gives the thread its prompt minimap.
        TimelineEntry::User {
            id: "u-2".to_owned(),
            text: "And keep the composer usable.".to_owned(),
            created_by_agent: false,
            sender: None,
            created_at: Some("2026-11-22T15:02:00.000Z".to_owned()),
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some("run-2".to_owned()),
        },
    ];
    thread
}

fn settle(cx: &mut TestAppContext, window: AnyWindowHandle) {
    for _ in 0..4 {
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .expect("mounted window");
        cx.run_until_parked();
    }
}

/// A window with the long thread open, a model with an effort word and the right panel open.
pub(super) fn mount_thread(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(linked_mini_shell("/tmp/conn-narrow-thread", LONG_TITLE), cx);
            app.set_thread_for_test("thread-mini".to_owned(), long_thread(), cx);
            let composer = app.chat_for_test().read(cx).composer_for_test();
            composer.update(cx, |composer, cx| {
                composer.set_server_config(server_config_of("env-narrow"), cx);
                composer.set_model_selection(
                    Some("claudeAgent".to_owned()),
                    Some("claudeAgent".to_owned()),
                    "claude-sonnet-5-5".to_owned(),
                    None,
                    cx,
                );
            });
            // A thread opens with its own panels: show the right panel beside it.
            if !app.layout().right_panel_open {
                app.toggle_right_panel(cx);
            }
        });
    });
    settle(cx, window);
    (window, app)
}

/// Gives the right panel the room that leaves the thread `chat_px` wide.
fn set_chat_width(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    chat_px: f32,
) {
    let panel = TEST_WINDOW_WIDTH - BESIDE_CHAT_PX - chat_px;
    cx.update(|cx| app.update(cx, |app, cx| app.set_right_panel_width_for_test(panel, cx)));
    settle(cx, window);
}

fn bounds(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> Option<Bounds<Pixels>> {
    cx.update_window(window, |_, window, _| {
        window
            .try_find(id.to_owned())
            .map(|element| element.bounds())
    })
    .expect("mounted window")
}

fn must(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> Bounds<Pixels> {
    bounds(cx, window, id).unwrap_or_else(|| panic!("`{id}` is drawn"))
}

fn inside(outer: Bounds<Pixels>, inner: Bounds<Pixels>) -> bool {
    let slack = gpui_kit::px(0.5);
    inner.left() >= outer.left() - slack
        && inner.right() <= outer.right() + slack
        && inner.top() >= outer.top() - slack
        && inner.bottom() <= outer.bottom() + slack
}

#[gpui_kit::test]
fn a_thread_of_360_or_less_has_16px_sides_and_leaves_out_the_project_and_effort_word(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_thread(cx);
    for (chat_px, width, padding) in [
        (361.0, ChatWidth::Regular, 48.0),
        (360.0, ChatWidth::Narrow, 16.0),
        (280.0, ChatWidth::Narrow, 16.0),
    ] {
        set_chat_width(cx, window, &app, chat_px);
        let column = must(cx, window, "conn-chat-column");
        assert_eq!(f32::from(column.size.width), chat_px, "the thread as drawn");
        let (laid_out, lane_px) =
            cx.read(|cx| app.read(cx).chat_for_test().read(cx).width_for_test());
        assert_eq!(laid_out, width, "at {chat_px}");

        // The composer and the measured message lane share the padding.
        let card = must(cx, window, "chat-composer-card");
        assert_eq!(
            f32::from(card.left() - column.left()),
            EDGE_PX + padding,
            "at {chat_px}"
        );
        assert_eq!(
            f32::from(column.right() - card.right()),
            EDGE_PX + padding,
            "at {chat_px}"
        );
        assert_eq!(
            lane_px,
            chat_px - 2.0 * (EDGE_PX + padding),
            "rows measured at {chat_px}"
        );
        assert_eq!(f32::from(card.size.width), lane_px, "at {chat_px}");

        let narrow = width == ChatWidth::Narrow;
        assert_eq!(
            bounds(cx, window, "header-project-chip").is_none(),
            narrow,
            "the project name at {chat_px}"
        );
        assert_eq!(
            bounds(cx, window, "chat-composer-effort").is_none(),
            narrow,
            "the effort word at {chat_px}"
        );
        // The prompt minimap stays, in the 16px gutter of a narrow thread.
        let rail = must(cx, window, "chat-toc-rail");
        let rail_left = if narrow { 6.0 } else { 12.0 };
        assert_eq!(
            f32::from(rail.left() - column.left()),
            EDGE_PX + rail_left,
            "at {chat_px}"
        );
        assert!(
            bounds(cx, window, "chat-toc-tick-1").is_some(),
            "a turn to jump to"
        );
    }
}

#[gpui_kit::test]
fn a_280px_thread_keeps_its_title_controls_composer_and_details_card_inside(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_thread(cx);
    set_chat_width(cx, window, &app, 280.0);
    let column = must(cx, window, "conn-chat-column");

    // The long title is cut short before the details toggle, which stays in the thread.
    let title = must(cx, window, "header-thread-title");
    let details = must(cx, window, "header-thread-details");
    assert!(
        title.right() <= details.left(),
        "{title:?} before {details:?}"
    );
    assert!(inside(column, details), "{details:?} in {column:?}");

    // Two staged files: a long name truncates inside its chip, and both chips stay in the box.
    let composer = cx.read(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    let staged: Vec<u64> = [
        "a-very-long-attachment-file-name-for-narrow-threads.txt",
        "notes.md",
    ]
    .into_iter()
    .map(|name| {
        cx.update_window(window, |_, window, cx| {
            composer.update(cx, |composer, cx| {
                composer.stage_image_for_test(name, "text/plain", b"synthetic".to_vec(), window, cx)
            })
        })
        .expect("mounted window")
    })
    .collect();
    settle(cx, window);

    // The prompt, model picker, microphone and send button stay in the composer.
    let card = must(cx, window, "chat-composer-card");
    for local_id in staged {
        let chip = must(cx, window, &format!("composer-att-{local_id}"));
        assert!(inside(card, chip), "attachment {chip:?} in {card:?}");
    }
    for id in ["chat-composer-model-picker", "chat-composer-mic"] {
        let control = must(cx, window, id);
        assert!(inside(card, control), "`{id}` {control:?} in {card:?}");
    }
    // The attach and microphone buttons keep their full 28px.
    for id in ["chat-composer-attach", "chat-composer-mic"] {
        assert_eq!(f32::from(must(cx, window, id).size.width), 28.0, "`{id}`");
    }
    let send = bounds(cx, window, "chat-composer-send")
        .or_else(|| bounds(cx, window, "chat-composer-send-disabled"))
        .expect("the send button is drawn");
    assert!(inside(card, send), "send {send:?} in {card:?}");
    let picker = must(cx, window, "chat-composer-model-picker");
    let mic = must(cx, window, "chat-composer-mic");
    assert!(picker.right() <= mic.left(), "{picker:?} before {mic:?}");
    // The permissions chip gives way to its icon before the model's name does.
    let permissions = must(cx, window, "composer-permissions-chip");
    assert!(
        permissions.right() <= mic.left(),
        "{permissions:?} before {mic:?}"
    );
    assert!(
        f32::from(picker.size.width) >= 80.0,
        "the model picker keeps its icon and some of its name: {picker:?}"
    );

    // The 280px details card narrows to keep its gaps inside the thread.
    cx.update_window(window, |_, window, cx| {
        window.click("header-thread-details", cx)
    })
    .expect("mounted window");
    settle(cx, window);
    let card = must(cx, window, "thread-details-card");
    assert!(inside(column, card), "{card:?} in {column:?}");
    assert_eq!(
        f32::from(card.size.width),
        280.0 - 2.0 * crate::header::details_card::THREAD_DETAILS_CARD_GAP_PX
    );
}

/// Boxes that overlap by more than a hairline.
fn overlap(a: Bounds<Pixels>, b: Bounds<Pixels>) -> bool {
    let slack = gpui_kit::px(0.5);
    a.left() < b.right() - slack
        && b.left() < a.right() - slack
        && a.top() < b.bottom() - slack
        && b.top() < a.bottom() - slack
}

#[gpui_kit::test]
fn a_280px_composer_fits_a_finished_plan_with_its_chips_and_usage(cx: &mut TestAppContext) {
    let (window, app) = mount_thread(cx);
    set_chat_width(cx, window, &app, 280.0);
    let composer = cx.read(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    cx.update(|cx| composer.update(cx, |composer, cx| composer.show_finished_plan_for_test(cx)));
    settle(cx, window);

    let card = must(cx, window, "chat-composer-card");
    let ids = [
        "chat-composer-attach",
        "chat-composer-model-picker",
        "composer-permissions-chip",
        "composer-plan-mode-toggle",
        "composer-context-meter",
        "chat-composer-mic",
        "chat-composer-implement",
    ];
    let controls: Vec<_> = ids.iter().map(|id| (*id, must(cx, window, id))).collect();
    for (id, control) in &controls {
        assert!(inside(card, *control), "`{id}` {control:?} in {card:?}");
    }
    for (i, (a, a_box)) in controls.iter().enumerate() {
        for (b, b_box) in &controls[i + 1..] {
            assert!(
                !overlap(*a_box, *b_box),
                "`{a}` {a_box:?} and `{b}` {b_box:?}"
            );
        }
    }
    // The microphone and Implement take a line of their own, so the model picker keeps its room.
    let picker = must(cx, window, "chat-composer-model-picker");
    let actions = must(cx, window, "chat-composer-actions");
    assert!(
        actions.top() >= picker.bottom(),
        "{actions:?} under {picker:?}"
    );
    assert!(f32::from(picker.size.width) >= 80.0, "{picker:?}");
}

#[gpui_kit::test]
fn a_280px_composer_keeps_one_line_while_its_controls_fit(cx: &mut TestAppContext) {
    let (window, app) = mount_thread(cx);
    set_chat_width(cx, window, &app, 280.0);
    let picker = must(cx, window, "chat-composer-model-picker");
    let actions = must(cx, window, "chat-composer-actions");
    assert_eq!(picker.center().y, actions.center().y, "one line");
}

/// Clicks the window at `at`, as a pointer does.
fn click_at(cx: &mut TestAppContext, window: AnyWindowHandle, at: gpui_kit::Point<Pixels>) {
    cx.update_window(window, |_, window, cx| {
        window.pointer_move(at, None, cx);
        window.pointer_down(at, gpui_kit::MouseButton::Left, cx);
        window.pointer_up(at, gpui_kit::MouseButton::Left, cx);
        window.render_frame(cx);
    })
    .expect("mounted window");
    settle(cx, window);
}

#[gpui_kit::test]
fn a_narrow_minimap_takes_presses_in_the_gutter_and_leaves_the_messages_theirs(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_thread(cx);
    set_chat_width(cx, window, &app, 280.0);
    let column = must(cx, window, "conn-chat-column");
    let gutter_end = column.left() + gpui_kit::px(EDGE_PX + 16.0);
    let tick = must(cx, window, "chat-toc-tick-1");
    for id in [
        "chat-toc-tick-1",
        "chat-toc-tick-2",
        "chat-toc-prev",
        "chat-toc-next",
    ] {
        let control = must(cx, window, id);
        assert!(
            control.right() <= gutter_end,
            "`{id}` {control:?} ends in the gutter"
        );
    }
    let anchored = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            app.read(cx)
                .chat_for_test()
                .read(cx)
                .anchored_prompt_for_test()
        })
    };
    assert_eq!(anchored(cx), None);
    // A press on the first characters of a line beside the rail is the message's.
    let message_edge = gpui_kit::point(gutter_end + gpui_kit::px(2.0), tick.center().y);
    click_at(cx, window, message_edge);
    assert_eq!(anchored(cx), None, "the reading position stays");
    // A press in the gutter jumps to the turn.
    click_at(cx, window, tick.center());
    assert_eq!(anchored(cx).as_deref(), Some("u-1"));
}

/// The turn the reader last jumped to with the minimap.
fn anchored_turn(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Option<String> {
    cx.read(|cx| {
        app.read(cx)
            .chat_for_test()
            .read(cx)
            .anchored_prompt_for_test()
    })
}

#[gpui_kit::test]
fn the_gap_is_dragged_from_beside_an_enabled_minimap_chevron(cx: &mut TestAppContext) {
    let (window, app) = mount_thread(cx);
    set_chat_width(cx, window, &app, 280.0);
    // On the first turn, the chevron to the next one works.
    let tick = must(cx, window, "chat-toc-tick-1").center();
    click_at(cx, window, tick);
    assert_eq!(anchored_turn(cx, &app).as_deref(), Some("u-1"));

    let sidebar = |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).layout().sidebar_width);
    for id in ["chat-toc-next", "chat-toc-prev"] {
        let before = sidebar(cx);
        let chevron = must(cx, window, id);
        let left = must(cx, window, "conn-chat-column").left();
        assert!(
            chevron.left() >= left + gpui_kit::px(4.0),
            "{id} {chevron:?}"
        );
        assert!(
            chevron.right() <= left + gpui_kit::px(EDGE_PX + 16.0),
            "{id} {chevron:?} stays in the gutter"
        );
        let from = gpui_kit::point(left + gpui_kit::px(3.0), chevron.center().y);
        let to = from + gpui_kit::point(gpui_kit::px(20.0), gpui_kit::px(0.0));
        cx.update_window(window, |_, window, cx| {
            window.pointer_move(from, None, cx);
            window.pointer_down(from, gpui_kit::MouseButton::Left, cx);
            window.render_frame(cx);
            window.pointer_move(to, Some(gpui_kit::MouseButton::Left), cx);
            window.render_frame(cx);
            window.pointer_up(to, gpui_kit::MouseButton::Left, cx);
        })
        .expect("mounted window");
        settle(cx, window);
        assert_eq!(sidebar(cx), before + 20.0, "{id}: the sidebar follows");
        assert_eq!(
            anchored_turn(cx, &app).as_deref(),
            Some("u-1"),
            "{id}: the turn stays"
        );
    }
    // The first point past the strip is the chevron's.
    let next = must(cx, window, "chat-toc-next");
    let edge = gpui_kit::point(next.left() + gpui_kit::px(0.5), next.center().y);
    click_at(cx, window, edge);
    assert_eq!(anchored_turn(cx, &app).as_deref(), Some("u-2"));
}

/// Whether the fill that covers `over` is drawn after everything `under` paints.
fn drawn_over(window: &gpui_kit::Window, over: Bounds<Pixels>, under: Bounds<Pixels>) -> bool {
    let scale = window.scale_factor();
    let last = |shows: &dyn Fn(Bounds<Pixels>) -> bool| {
        let fills = window.painted_quads().into_iter().filter(|quad| {
            let at = |v: gpui_kit::ScaledPixels| gpui_kit::px(v.as_f32() / scale);
            let b = quad.bounds;
            shows(Bounds::from_corners(
                gpui_kit::point(at(b.left()), at(b.top())),
                gpui_kit::point(at(b.right()), at(b.bottom())),
            ))
        });
        fills.map(|quad| quad.order).max().expect("a fill")
    };
    last(&|quad| inside(quad, over) && inside(over, quad)) > last(&|quad| inside(under, quad))
}

#[gpui_kit::test]
fn a_narrow_window_puts_the_threads_minimap_under_the_open_sidebar(cx: &mut TestAppContext) {
    let (window, app) = mount_thread(cx);
    // Rows down the whole sidebar, so one lies over the ticks.
    let mut shell = linked_mini_shell("/tmp/conn-narrow-thread", LONG_TITLE);
    let row = shell.threads[0].clone();
    for n in 0..30 {
        let mut other = row.clone();
        other.id = format!("thread-row-{n}");
        other.title = format!("Row {n}");
        shell.threads.push(other);
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.toggle_right_panel(cx);
            app.toggle_sidebar(cx);
        });
    });
    cx.simulate_window_resize(
        window,
        gpui_kit::size(gpui_kit::px(700.0), gpui_kit::px(TEST_WINDOW_HEIGHT)),
    );
    settle(cx, window);
    let selected =
        |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).layout().selected_thread_id.clone());
    let thread = selected(cx);
    let toggle_sidebar = |cx: &mut TestAppContext| {
        cx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar(cx)));
        settle(cx, window);
    };

    // Under the sidebar the minimap is neither seen nor pressed: the row over it is.
    toggle_sidebar(cx);
    let rail = must(cx, window, "chat-toc-rail");
    let list = Bounds::new(
        gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(0.0)),
        gpui_kit::size(gpui_kit::px(233.0), gpui_kit::px(TEST_WINDOW_HEIGHT)),
    );
    assert!(inside(list, rail), "the sidebar covers {rail:?}");
    let tick = must(cx, window, "chat-toc-tick-1");
    cx.update_window(window, |_, window, _| {
        assert!(
            drawn_over(window, list, tick),
            "the sidebar hides the ticks"
        );
    })
    .expect("mounted window");
    let anchored = anchored_turn(cx, &app);
    // Above its middle, which is in the space between two rows.
    let on_tick = gpui_kit::point(tick.center().x, tick.top() + gpui_kit::px(2.0));
    click_at(cx, window, on_tick);
    assert_eq!(
        anchored_turn(cx, &app),
        anchored,
        "the thread does not jump"
    );
    let row = selected(cx).expect("a thread");
    assert!(
        row.starts_with("thread-row-"),
        "the row took the press: {row}"
    );

    // Closed again, the minimap works as before.
    toggle_sidebar(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread(thread.clone().expect("a thread"), cx);
        })
    });
    settle(cx, window);
    for (id, turn) in [("chat-toc-tick-1", "u-1"), ("chat-toc-next", "u-2")] {
        let at = must(cx, window, id).center();
        click_at(cx, window, at);
        assert_eq!(anchored_turn(cx, &app).as_deref(), Some(turn), "{id}");
    }

    // Beside an open right panel the minimap is not covered and keeps its presses.
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    settle(cx, window);
    let at = must(cx, window, "chat-toc-tick-1").center();
    click_at(cx, window, at);
    assert_eq!(anchored_turn(cx, &app).as_deref(), Some("u-1"));
}

#[gpui_kit::test]
fn a_narrow_window_puts_the_latest_pill_under_the_right_panel(cx: &mut TestAppContext) {
    let (window, app) = mount_thread(cx);
    let mut thread = long_thread();
    for n in 0..40 {
        thread.entries.push(TimelineEntry::Assistant {
            id: format!("a-more-{n}"),
            markdown: "One more paragraph.".to_owned(),
            streaming: false,
            created_at: Some("2026-11-22T15:03:00.000Z".to_owned()),
            run_id: Some("run-2".to_owned()),
            status: ItemStatus::Completed,
        });
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test("thread-mini".to_owned(), thread, cx);
            app.toggle_right_panel(cx);
            app.toggle_sidebar(cx);
        });
    });
    // The pill is centred at 250; the panel lies over the window from 190.
    cx.simulate_window_resize(
        window,
        gpui_kit::size(gpui_kit::px(500.0), gpui_kit::px(TEST_WINDOW_HEIGHT)),
    );
    settle(cx, window);
    let toggle_panel = |cx: &mut TestAppContext| {
        cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
        settle(cx, window);
    };
    let scroll_up = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "chat-timeline-scroll",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
                    gpui_kit::px(0.0),
                    gpui_kit::px(400.0),
                )),
                cx,
            );
        })
        .expect("mounted window");
        settle(cx, window);
    };
    scroll_up(cx);
    let pill = must(cx, window, "chat-scroll-to-bottom");
    toggle_panel(cx);
    let panel = Bounds::new(
        gpui_kit::point(gpui_kit::px(190.0), gpui_kit::px(44.0)),
        gpui_kit::size(gpui_kit::px(310.0), gpui_kit::px(TEST_WINDOW_HEIGHT - 44.0)),
    );
    let covered = must(cx, window, "chat-scroll-to-bottom");
    assert_eq!(covered, pill, "in the same place");
    assert!(inside(panel, covered), "the panel covers {covered:?}");
    cx.update_window(window, |_, window, _| {
        assert!(
            drawn_over(window, panel, covered),
            "the panel hides the pill"
        );
    })
    .expect("mounted window");
    click_at(cx, window, covered.center());
    assert!(
        bounds(cx, window, "chat-scroll-to-bottom").is_some(),
        "the press does not reach the thread"
    );
    toggle_panel(cx);
    click_at(cx, window, pill.center());
    assert!(
        bounds(cx, window, "chat-scroll-to-bottom").is_none(),
        "uncovered, it goes to the latest message"
    );
}

#[gpui_kit::test]
fn the_model_picker_shows_model_names_beside_a_280px_thread(cx: &mut TestAppContext) {
    let (window, app) = mount_thread(cx);
    set_chat_width(cx, window, &app, 280.0);
    let composer = cx.read(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| composer.toggle_model_picker(window, cx));
    })
    .expect("mounted window");
    settle(cx, window);

    let column = must(cx, window, "conn-chat-column");
    let popup = must(cx, window, "composer-model-picker-popup");
    assert!(
        popup.left() >= column.left() && popup.right() <= column.right(),
        "{popup:?} in {column:?}"
    );
    // The settings go under the list, which keeps the panel's whole width.
    let models = must(cx, window, "model-picker-models");
    let settings = must(cx, window, "model-picker-settings");
    assert!(
        settings.top() >= models.bottom(),
        "{settings:?} under {models:?}"
    );
    // The list keeps room for a name after a row's padding, mark, star and check (100px).
    assert!(f32::from(models.size.width) >= 180.0, "{models:?}");
    // Each model of the provider shows its name inside the list.
    for slug in ["claude-opus-5-5", "claude-sonnet-5-5"] {
        let name = must(cx, window, &format!("model-picker-name-claudeAgent-{slug}"));
        assert!(
            f32::from(name.size.width) >= 24.0,
            "`{slug}` shows its name: {name:?}"
        );
        assert!(inside(models, name), "`{slug}` {name:?} in {models:?}");
    }
}

/// A window `width` wide with the sidebar closed and the right panel leaving the thread `chat_px`,
/// showing `thread_id` of `shell`.
fn mount_sidebarless(
    cx: &mut TestAppContext,
    shell: conn_state::ShellState,
    thread_id: &str,
    (width, chat_px): (f32, f32),
) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let (window, app) = mount_app(cx);
    let thread_id = thread_id.to_owned();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            let mut thread = ThreadState::new(thread_id.clone());
            thread.synchronized = true;
            app.set_thread_for_test(thread_id.clone(), thread, cx);
            if !app.layout().right_panel_open {
                app.toggle_right_panel(cx);
            }
            if app.layout().sidebar_open {
                app.toggle_sidebar(cx);
            }
            // The window less the thread and the panel's gap.
            app.set_right_panel_width_for_test(width - chat_px - 4.0, cx);
        });
    });
    cx.simulate_window_resize(
        window,
        gpui_kit::size(gpui_kit::px(width), gpui_kit::px(700.0)),
    );
    cx.run_until_parked();
    settle(cx, window);
    assert_eq!(
        f32::from(must(cx, window, "conn-chat-column").size.width),
        chat_px
    );
    (window, app)
}

/// The long thread's shell with a subagent of it, `thread-child`.
fn shell_with_child(project_title: &str) -> conn_state::ShellState {
    let mut shell = linked_mini_shell("/tmp/conn-narrow-thread", LONG_TITLE);
    shell.projects[0].title = project_title.to_owned();
    let mut child = shell.threads[0].clone();
    child.id = "thread-child".to_owned();
    child.title = "Child thread with a title far too long for a narrow header".to_owned();
    child.lineage = conn_contract::from_json(serde_json::json!({
        "parentThreadId": "thread-mini",
        "rootThreadId": "thread-mini",
        "relationshipToParent": "subagent",
    }))
    .expect("a subagent lineage");
    shell.threads.push(child);
    conn_state::ShellState::from_parts(
        shell.projects,
        shell.threads,
        shell.archived_threads,
        shell.sequence,
    )
}

/// The title and its Thread Actions chevron are drawn inside the breadcrumb, before the details
/// toggle, at least `HEADER_TITLE_MIN_PX` wide.
fn assert_title_usable(cx: &mut TestAppContext, window: AnyWindowHandle) {
    let breadcrumb = must(cx, window, "header-breadcrumb");
    let title = must(cx, window, "header-thread-title");
    let chevron = must(cx, window, "header-thread-title-chevron");
    let details = must(cx, window, "header-thread-details");
    assert!(f32::from(title.size.width) >= 40.0, "{title:?}");
    assert!(
        inside(breadcrumb, title),
        "{title:?} shown in {breadcrumb:?}"
    );
    assert!(inside(breadcrumb, chevron), "{chevron:?} in {breadcrumb:?}");
    assert!(
        title.right() <= details.left(),
        "{title:?} before {details:?}"
    );
}

#[gpui_kit::test]
fn a_child_thread_keeps_its_title_and_parent_link_with_the_sidebar_closed(cx: &mut TestAppContext) {
    // 900 - 280 - 1: a 619px panel.
    let (window, app) = mount_sidebarless(
        cx,
        shell_with_child("conn-gpui"),
        "thread-child",
        (900.0, 280.0),
    );
    assert_title_usable(cx, window);
    let breadcrumb = must(cx, window, "header-breadcrumb");
    let parent = must(cx, window, "parent-thread-crumb");
    let title = must(cx, window, "header-thread-title");
    assert!(
        f32::from(parent.size.width) >= 20.0,
        "a parent target: {parent:?}"
    );
    assert!(inside(breadcrumb, parent), "{parent:?} in {breadcrumb:?}");
    assert!(
        parent.right() <= title.left(),
        "{parent:?} before {title:?}"
    );
    // A pointer click on it opens the parent.
    click_at(cx, window, parent.center());
    assert_eq!(
        cx.read(|cx| app.read(cx).layout().selected_thread_id.clone())
            .as_deref(),
        Some("thread-mini")
    );
}

#[gpui_kit::test]
fn a_361px_thread_keeps_its_title_beside_a_long_project_name(cx: &mut TestAppContext) {
    let project = "A project name long enough to fill the whole breadcrumb on its own";
    for (thread, parent) in [("thread-mini", false), ("thread-child", true)] {
        let (window, _app) =
            mount_sidebarless(cx, shell_with_child(project), thread, (900.0, 361.0));
        assert_title_usable(cx, window);
        // The project stays, squeezed to its favicon and first letters.
        let chip = must(cx, window, "header-project-chip");
        assert!(f32::from(chip.size.width) >= 40.0, "{chip:?}");
        assert!(inside(must(cx, window, "header-breadcrumb"), chip));
        if parent {
            let crumb = must(cx, window, "parent-thread-crumb");
            assert!(f32::from(crumb.size.width) >= 20.0, "{crumb:?}");
        }
    }
}

/// Double-clicks the header title, as a pointer does, and types `text` into the editor.
fn rename_in_header(cx: &mut TestAppContext, window: AnyWindowHandle, text: &str) {
    let at = must(cx, window, "header-thread-title").center();
    cx.update_window(window, |_, window, cx| {
        window.pointer_move(at, None, cx);
        window.pointer_down(at, gpui_kit::MouseButton::Left, cx);
        window.pointer_up(at, gpui_kit::MouseButton::Left, cx);
        window.dispatch_event(
            gpui_kit::InputEvent::to_platform_input(gpui_kit::MouseDownEvent {
                button: gpui_kit::MouseButton::Left,
                position: at,
                modifiers: window.modifiers(),
                click_count: 2,
                first_mouse: false,
            }),
            cx,
        );
        window.dispatch_event(
            gpui_kit::InputEvent::to_platform_input(gpui_kit::MouseUpEvent {
                button: gpui_kit::MouseButton::Left,
                position: at,
                modifiers: window.modifiers(),
                click_count: 2,
            }),
            cx,
        );
        window.render_frame(cx);
    })
    .expect("mounted window");
    settle(cx, window);
    cx.update_window(window, |_, window, cx| {
        window.press("cmd-a", cx);
        window.input(text, cx);
        window.render_frame(cx);
    })
    .expect("mounted window");
    settle(cx, window);
}

#[gpui_kit::test]
fn the_header_rename_keeps_room_to_edit_beside_a_parent_and_a_long_project(
    cx: &mut TestAppContext,
) {
    let project = "A project name long enough to fill the whole breadcrumb on its own";
    for chat_px in [280.0, 361.0] {
        let (window, app) = mount_sidebarless(
            cx,
            shell_with_child(project),
            "thread-child",
            (900.0, chat_px),
        );
        rename_in_header(cx, window, "Renamed");
        let breadcrumb = must(cx, window, "header-breadcrumb");
        let editor = must(cx, window, "header-thread-rename");
        // 40px with its 4px padding and 1px border: 30px of text on screen.
        assert!(
            f32::from(editor.size.width) >= 40.0,
            "at {chat_px}: {editor:?}"
        );
        assert!(
            inside(breadcrumb, editor),
            "at {chat_px}: {editor:?} in {breadcrumb:?}"
        );
        assert!(
            editor.right() <= must(cx, window, "header-thread-details").left(),
            "at {chat_px}"
        );
        // What is typed lands in the editor.
        let typed = cx.read(|cx| app.read(cx).rename_input_value_for_test(cx));
        assert_eq!(typed, "Renamed", "at {chat_px}");
        // The parent crumb still gives a way back.
        assert!(f32::from(must(cx, window, "parent-thread-crumb").size.width) >= 20.0);
    }
}

#[gpui_kit::test]
fn the_context_popover_stays_in_the_window_beside_a_280px_thread(cx: &mut TestAppContext) {
    // The sidebar closed puts the 280px thread, and its meter, at the window's left edge.
    let (window, app) = mount_sidebarless(
        cx,
        shell_with_child("conn-gpui"),
        "thread-mini",
        (900.0, 280.0),
    );
    let composer = cx.read(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    cx.update(|cx| {
        composer.update(cx, |composer, cx| {
            composer.show_default_permissions_and_usage_for_test(cx);
        });
    });
    settle(cx, window);
    // The meter shares one line with the microphone and Send, well left of the thread's edge.
    let meter = must(cx, window, "composer-context-meter");
    let actions = must(cx, window, "chat-composer-actions");
    assert_eq!(meter.center().y, actions.center().y, "one line");
    assert!(bounds(cx, window, "composer-permissions-chip").is_none());
    cx.update_window(window, |_, window, cx| {
        window.click("composer-context-meter", cx)
    })
    .expect("mounted window");
    settle(cx, window);

    let popup = must(cx, window, "composer-context-meter-popup");
    assert_eq!(f32::from(popup.size.width), 240.0);
    // GPUI moves it in by whole points from a place on a half one.
    assert!(
        f32::from(popup.left()) >= 7.5,
        "{popup:?} inside the window"
    );
    assert!(f32::from(popup.right()) <= 900.0 - 8.0, "{popup:?}");
    // Still over the meter, with the hover area reaching down to it, so the pointer crosses
    // from the meter to the popover without leaving both.
    let area = must(cx, window, "composer-context-meter-hover-area");
    assert_eq!(area.bottom(), meter.top(), "{area:?} on {meter:?}");
    assert!(
        area.left() <= meter.left() && meter.right() <= area.right(),
        "{area:?} over {meter:?}"
    );
}
