//! What waits for an answer, the queue and the composer share the bottom of the thread. None of
//! them covers another, and the messages behind them take no press in the space between them.
//! In the shortest window they give way, in this order: the request's body, then the prompt's
//! lines, each of which scrolls; the actions and the latest message keep their place.

use std::cell::RefCell;
use std::rc::Rc;

use conn_state::{PendingRequest, ThreadState, TimelineEntry};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, MouseButton, Pixels, Point, ScrollDelta,
    TestAppContext, point, px, size,
};

use super::composer::{connect_mock, upload_mock_server};
use super::queue_tray::working_thread_with_queue;
use super::{TEST_WINDOW_HEIGHT, TEST_WINDOW_WIDTH, kitchen_sink_shell, kitchen_sink_thread};
use super::{mount_app, settle_timeline};
use crate::app::ConnMacApp;
use crate::chat::{ChatEvent, ChatView};

const THREAD: &str = "thread-selected";
const QUEUED: [&str; 4] = ["first", "second", "third", "fourth"];
const QUESTION: &str = "question-banner-input-1";
const LAST: &str = "assistant-body-last";
/// How much of a 22.75px line of text shows when only the space above its letters is cut off.
const LINE_INK: f32 = 18.0;

/// What the thread asks for.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Asks {
    Nothing,
    Approval,
    /// A question, of `options` options.
    Question(usize),
    /// Both: a question the user is answering, and an approval behind it.
    Both(usize),
}

/// A thread with a long answer, `asks` and `queued` messages in line.
fn thread(asks: Asks, queued: &[&str]) -> ThreadState {
    static REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let mut thread = working_thread_with_queue(queued);
    thread.revision = REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    thread.entries.insert(
        1,
        TimelineEntry::Assistant {
            id: "last".to_owned(),
            markdown: "One long paragraph that fills the thread behind the dock. ".repeat(160),
            streaming: false,
            created_at: None,
            run_id: Some("run-1".to_owned()),
            status: conn_state::ItemStatus::Completed,
        },
    );
    if let Asks::Question(count) | Asks::Both(count) = asks {
        let mut question = kitchen_sink_thread()
            .entries
            .into_iter()
            .find(|entry| matches!(entry, TimelineEntry::UserInputRequest { .. }))
            .expect("the kitchen sink asks a question");
        if let TimelineEntry::UserInputRequest { questions, .. } = &mut question {
            let option = questions[0].options[1].clone();
            questions[0].options = (0..count)
                .map(|n| {
                    let mut option = option.clone();
                    option.value = Some(format!("option-{n}"));
                    option.label = format!("Option {n}");
                    option
                })
                .collect();
        }
        thread.entries.push(question);
    }
    if matches!(asks, Asks::Approval | Asks::Both(_)) {
        thread.entries.push(TimelineEntry::Approval {
            id: "approval-1".to_owned(),
            title: "cargo test -p conn-app".to_owned(),
            detail: Some("command".to_owned()),
        });
        thread
            .approval_requests
            .insert("approval-1".to_owned(), "req-1".to_owned());
        thread.pending_requests.insert(
            "req-1".to_owned(),
            PendingRequest {
                answerable: true,
                supports_feedback: false,
            },
        );
    }
    thread
}

struct Dock {
    /// The approvals answered, by entry, and the queued messages saved, by text.
    approved: Rc<RefCell<Vec<String>>>,
    saved: Rc<RefCell<Vec<String>>>,
    window: AnyWindowHandle,
    app: Entity<ConnMacApp>,
    chat: Entity<ChatView>,
}

impl Dock {
    fn mount(cx: &mut TestAppContext, asks: Asks, queued: &[&str], strip: bool) -> Self {
        let (window, app) = mount_app(cx);
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let approved = Rc::new(RefCell::new(Vec::new()));
        let saved = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let (approved, saved) = (Rc::clone(&approved), Rc::clone(&saved));
            cx.subscribe(&chat, move |_, event: &ChatEvent, _| match event {
                ChatEvent::Approval { entry_id, decision } if decision == "accept" => {
                    approved.borrow_mut().push(entry_id.clone());
                }
                ChatEvent::EditQueuedMessage { text, .. } => {
                    saved.borrow_mut().push(text.clone());
                }
                _ => {}
            })
            .detach();
        });
        let dock = Self {
            approved,
            saved,
            window,
            app,
            chat,
        };
        cx.update(|cx| {
            dock.app.update(cx, |app, cx| {
                app.set_shell(kitchen_sink_shell(), cx);
                app.set_persist_composer_context_strip(strip, cx);
            });
        });
        dock.show(cx, thread(asks, queued));
        dock
    }

    fn show(&self, cx: &mut TestAppContext, thread: ThreadState) {
        cx.update(|cx| {
            self.app.update(cx, |app, cx| {
                app.set_thread_for_test(THREAD.to_owned(), thread, cx);
            });
        });
        settle_timeline(cx, self.window);
    }

    fn act(
        &self,
        cx: &mut TestAppContext,
        act: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App),
    ) {
        cx.update_window(self.window, |_, window, cx| act(window, cx))
            .expect("mounted window");
        settle_timeline(cx, self.window);
    }

    fn find(&self, cx: &mut TestAppContext, id: &str) -> Option<Bounds<Pixels>> {
        cx.update_window(self.window, |_, window, _| {
            window.try_find(id.to_owned()).map(|found| found.bounds())
        })
        .expect("mounted window")
    }

    fn must(&self, cx: &mut TestAppContext, id: &str) -> Bounds<Pixels> {
        self.find(cx, id)
            .unwrap_or_else(|| panic!("`{id}` is drawn"))
    }

    /// Focuses the prompt and types `text`.
    fn type_text(&self, cx: &mut TestAppContext, text: &str) {
        self.act(cx, |window, cx| {
            self.chat
                .update(cx, |chat, cx| chat.focus_composer(window, cx));
            window.render_frame(cx);
            window.input(text, cx);
        });
    }

    fn prompt(&self, cx: &mut TestAppContext) -> String {
        let composer = cx.read(|cx| self.chat.read(cx).composer_for_test());
        cx.read(|cx| composer.read(cx).draft_text_for_test(cx))
    }

    /// Moves the pointer to `to` in steps, as a hand does, drawing a frame after each.
    fn travel(&self, cx: &mut TestAppContext, from: Point<Pixels>, to: Point<Pixels>) {
        for step in 0..=24_u8 {
            let part = f32::from(step) / 24.0;
            let at = point(
                from.x + (to.x - from.x) * part,
                from.y + (to.y - from.y) * part,
            );
            cx.update_window(self.window, |_, window, cx| {
                window.pointer_move(at, None, cx);
                window.render_frame(cx);
            })
            .expect("mounted window");
            cx.run_until_parked();
        }
    }

    /// Presses the left button where the pointer already is. What it sends is delivered before the
    /// next frame, as the platform does.
    fn press_here(&self, cx: &mut TestAppContext, at: Point<Pixels>) {
        use gpui_kit::InputEvent as _;
        cx.update_window(self.window, |_, window, cx| {
            window.pointer_down(at, MouseButton::Left, cx);
        })
        .expect("mounted window");
        cx.update_window(self.window, |_, window, cx| {
            let up = gpui_kit::MouseUpEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: gpui_kit::Modifiers::default(),
                click_count: 1,
            };
            window.dispatch_event(up.to_platform_input(), cx);
        })
        .expect("mounted window");
        settle_timeline(cx, self.window);
    }

    fn right_click(&self, cx: &mut TestAppContext, at: Point<Pixels>) {
        self.act(cx, |window, cx| {
            window.pointer_move(at, None, cx);
            window.pointer_down(at, MouseButton::Right, cx);
            window.pointer_up(at, MouseButton::Right, cx);
        });
    }

    fn message_menu_open(&self, cx: &mut TestAppContext) -> bool {
        cx.update_window(self.window, |_, window, _| {
            window.try_find_by_label("Message menu").is_some()
        })
        .expect("mounted window")
    }

    fn scroll_top(&self, cx: &mut TestAppContext) -> Point<Pixels> {
        cx.read(|cx| self.chat.read(cx).timeline_scroll_for_test())
    }

    /// Connects the chat to a server, which an answer needs.
    fn connect(&self, cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (server, _) = upload_mock_server("synthetic", 0);
        let connection = connect_mock(server);
        cx.update(|cx| {
            self.chat
                .update(cx, |chat, cx| chat.set_connection(Some(connection), cx));
        });
        settle_timeline(cx, self.window);
    }

    /// Loads the queued message `n` into the prompt, as its Edit does.
    fn edit_queued(&self, cx: &mut TestAppContext, n: usize) {
        self.act(cx, |window, cx| {
            self.chat.update(cx, |chat, cx| {
                chat.edit_queued_run_for_test(&format!("run-q-{n}"), window, cx);
            });
        });
    }

    /// Moves to the middle of `id` from where the pointer is, and presses it there.
    fn press_on(&self, cx: &mut TestAppContext, id: &str) {
        let at = self.must(cx, id).center();
        let from = cx
            .update_window(self.window, |_, window, _| window.mouse_position())
            .expect("mounted window");
        self.travel(cx, from, at);
        assert_eq!(
            self.must(cx, id).center(),
            at,
            "`{id}` waits for the pointer"
        );
        self.press_here(cx, at);
    }

    fn answer(&self, cx: &mut TestAppContext) -> String {
        cx.read(|cx| self.chat.read(cx).question_answer_for_test("input-1", "q1"))
            .unwrap_or_default()
    }

    fn order(&self, cx: &mut TestAppContext) -> Vec<String> {
        cx.read(|cx| self.chat.read(cx).request_stack_order_for_test())
    }
}

#[gpui_kit::test]
fn a_message_behind_the_dock_takes_no_press_in_the_gaps(cx: &mut TestAppContext) {
    let dock = Dock::mount(cx, Asks::Approval, &[], false);
    dock.type_text(cx, "a draft");
    // Up a little, so the paragraph runs on behind the request and the composer.
    dock.act(cx, |_, cx| {
        dock.chat.update(cx, |chat, cx| {
            chat.scroll_timeline_by_for_test(-700.0, cx);
        });
    });
    let (stack, card) = (
        dock.must(cx, "request-stack"),
        dock.must(cx, "chat-composer-card"),
    );
    let text = dock.must(cx, LAST);
    assert!(
        text.top() < stack.top() && text.bottom() > card.bottom(),
        "{text:?} behind {stack:?} and {card:?}"
    );
    let focused = |cx: &mut TestAppContext| {
        dock.act(cx, |window, cx| window.input("!", cx));
        dock.prompt(cx)
    };
    let x = card.left() + px(80.0);
    for (gap, y) in [
        ("over the composer", card.top() - px(4.0)),
        ("under it", card.bottom() + px(2.0)),
    ] {
        dock.right_click(cx, point(x, y));
        assert!(!dock.message_menu_open(cx), "no menu {gap}");
    }
    assert_eq!(focused(cx), "a draft!", "the prompt keeps the keyboard");

    // The wheel still scrolls the messages from the gap and from the composer.
    for y in [card.top() - px(4.0), card.center().y + px(20.0)] {
        let before = dock.scroll_top(cx);
        dock.act(cx, |window, cx| {
            window.pointer_move(point(x, y), None, cx);
            window.dispatch_event(
                gpui_kit::InputEvent::to_platform_input(gpui_kit::ScrollEvent {
                    position: point(x, y),
                    delta: ScrollDelta::Pixels(point(px(0.0), px(60.0))),
                    ..Default::default()
                }),
                cx,
            );
        });
        assert_eq!(
            dock.scroll_top(cx).y - before.y,
            px(60.0),
            "the wheel at {y:?}"
        );
    }

    // What shows of the same paragraph is selected and has its menu.
    let visible = stack.top() - px(60.0);
    dock.act(cx, |window, cx| {
        window.drag(point(x, visible), point(x + px(200.0), visible), cx);
    });
    let selected = cx
        .update_window(dock.window, |_, window, cx| {
            gpui_kit::base::TextSelection::selected_text(window, cx)
        })
        .expect("mounted window");
    assert!(!selected.is_empty(), "visible text is selected");
    dock.right_click(cx, point(x + px(100.0), visible));
    assert!(dock.message_menu_open(cx), "visible text has its menu");
}

/// The open queue stands under the request, which keeps its buttons in view and in reach of the
/// pointer that comes from the queue.
#[gpui_kit::test]
fn an_open_queue_covers_no_request_and_its_buttons_work(cx: &mut TestAppContext) {
    for strip in [false, true] {
        for asks in [Asks::Approval, Asks::Question(2), Asks::Both(2)] {
            let at = format!("{asks:?}, strip {strip}");
            let answering = asks != Asks::Approval;
            let first = if answering { Asks::Question(2) } else { asks };
            let dock = Dock::mount(cx, first, &QUEUED, strip);
            if answering {
                dock.type_text(cx, "partial");
            }
            if asks != first {
                // The approval comes while the question is being answered.
                dock.show(cx, thread(asks, &QUEUED));
            }
            dock.connect(cx);
            let order = dock.order(cx);
            let composer = dock.must(cx, "chat-composer-card");
            let closed = dock.must(cx, "request-stack");

            // The pointer opens the queue.
            let row = dock.must(cx, "chat-queue-tray").center();
            let from = point(row.x, composer.bottom() - px(20.0));
            dock.travel(cx, from, point(row.x, composer.top() - px(10.0)));
            let open = |cx: &mut TestAppContext| {
                cx.read(|cx| dock.chat.read(cx).queue_pile_open_for_test())
            };
            assert!(open(cx), "{at}");
            let button_id = if answering {
                "question-submit-input-1"
            } else {
                "approval-accept-req-1"
            };
            let attached = |cx: &mut TestAppContext| {
                let (stack, tray) = (
                    dock.must(cx, "request-stack"),
                    dock.must(cx, "chat-queue-tray"),
                );
                assert_eq!(
                    dock.must(cx, "chat-composer-card").bottom(),
                    composer.bottom(),
                    "{at}: the composer stays"
                );
                let gap = f32::from(tray.top() - stack.bottom());
                assert!((gap - 8.0).abs() <= 0.5, "{at}: {gap}px over the queue");
                let button = dock.must(cx, button_id);
                assert!(button.bottom() < tray.top(), "{at}: {button:?}");
                button
            };
            let button = attached(cx);
            assert_eq!(dock.must(cx, "chat-composer-card"), composer, "{at}");
            assert!(dock.must(cx, "request-stack").bottom() < closed.bottom());
            for n in 1..=4 {
                assert!(
                    dock.find(cx, &format!("chat-queue-row-{}-q-{n}", n - 1))
                        .is_some(),
                    "{at}: row {n}"
                );
            }

            // From the queue to the button: it does not move away on the way.
            dock.travel(cx, point(button.center().x, row.y), button.center());
            assert!(open(cx), "{at}: open while the pointer is on the request");
            assert_eq!(attached(cx), button, "{at}: the button waits");
            if answering {
                assert_eq!(dock.prompt(cx), "partial", "{at}");
                assert_eq!(dock.order(cx), order, "{at}");
                // The keyboard is still the prompt's.
                dock.act(cx, |window, cx| window.input(" answer", cx));
                assert_eq!(dock.prompt(cx), "partial answer", "{at}");
            }

            // Away from both, the queue folds and the request comes back down.
            dock.travel(cx, button.center(), point(button.center().x, px(80.0)));
            assert!(!open(cx), "{at}");
            assert_eq!(dock.must(cx, "request-stack"), closed, "{at}");

            // Editing a queued message holds it open without the pointer.
            dock.edit_queued(cx, 2);
            assert!(open(cx), "{at}: open while editing");
            assert_eq!(dock.prompt(cx), "second", "{at}");
            attached(cx);
            assert_eq!(dock.order(cx), order, "{at}: the order while editing");
            dock.act(cx, |window, cx| window.press("escape", cx));
            assert!(!open(cx), "{at}: closed after the edit");
            assert_eq!(dock.order(cx), order, "{at}");
            if answering {
                assert_eq!(dock.prompt(cx), "partial answer", "{at}");
            }

            // The button answers its request with the queue open.
            dock.travel(cx, from, point(row.x, composer.top() - px(10.0)));
            let button = attached(cx);
            dock.travel(cx, point(button.center().x, row.y), button.center());
            dock.press_here(cx, button.center());
            if answering {
                let answer =
                    cx.read(|cx| dock.chat.read(cx).question_answer_for_test("input-1", "q1"));
                assert!(
                    answer
                        .as_deref()
                        .is_some_and(|answer| answer.contains("partial answer")),
                    "{at}: {answer:?}"
                );
            } else {
                assert_eq!(*dock.approved.borrow(), ["approval-1"], "{at}");
            }
        }
    }
}

/// A queued message being edited has the prompt, and the request over it is still its own: Send
/// sends the answer typed before, not the edit; an option takes nothing from the edit; Approve
/// approves. The edit is there until it is saved, also when another request takes the top.
#[gpui_kit::test]
fn a_queued_edit_leaves_the_request_to_itself(cx: &mut TestAppContext) {
    const SEND: &str = "question-submit-input-1";
    for strip in [false, true] {
        let open = |dock: &Dock, cx: &mut TestAppContext| {
            cx.read(|cx| dock.chat.read(cx).queue_pile_open_for_test())
        };

        // Send answers with the partial answer, with an approval waiting behind the question.
        for asks in [Asks::Question(2), Asks::Both(2)] {
            let at = format!("{asks:?}, strip {strip}");
            let dock = Dock::mount(cx, Asks::Question(2), &QUEUED, strip);
            dock.connect(cx);
            dock.type_text(cx, "partial answer");
            dock.edit_queued(cx, 2);
            // It comes during the edit, and the answer typed before still keeps it behind.
            dock.show(cx, thread(asks, &QUEUED));
            assert_eq!(dock.order(cx)[0], "question:input-1", "{at}");
            let composer = dock.must(cx, "chat-composer-card");
            dock.press_on(cx, SEND);
            assert!(dock.answer(cx).contains("partial answer"), "{at}");
            assert!(!dock.answer(cx).contains("second"), "{at}");
            assert!(
                dock.saved.borrow().is_empty(),
                "{at}: the edit is not saved"
            );
            assert_eq!(dock.must(cx, "chat-composer-card"), composer, "{at}");
            assert!(open(&dock, cx), "{at}: still editing");

            // The keyboard is the edit's, also once the question is gone.
            dock.act(cx, |window, cx| window.input("!", cx));
            let rest = if asks == Asks::Question(2) {
                Asks::Nothing
            } else {
                Asks::Approval
            };
            dock.show(cx, thread(rest, &QUEUED));
            dock.act(cx, |window, cx| window.input("?", cx));
            let edited = dock.prompt(cx);
            assert!(
                edited.contains('!') && edited.contains('?') && edited.contains("second"),
                "{at}: {edited}"
            );
            if rest == Asks::Approval {
                dock.press_on(cx, "approval-accept-req-1");
                assert_eq!(*dock.approved.borrow(), ["approval-1"], "{at}");
                assert_eq!(dock.prompt(cx), edited, "{at}");
            }
            dock.act(cx, |window, cx| window.press("enter", cx));
            assert_eq!(*dock.saved.borrow(), [edited], "{at}: Enter saves the edit");
            assert_eq!(dock.prompt(cx), "", "{at}: the answer was sent");
        }

        // An option answers in place of what was typed, which goes to the thread's draft.
        let at = format!("an option, strip {strip}");
        let dock = Dock::mount(cx, Asks::Question(2), &QUEUED, strip);
        dock.connect(cx);
        dock.type_text(cx, "partial answer");
        dock.edit_queued(cx, 3);
        let option = cx
            .update_window(dock.window, |_, window, _| {
                let id = gpui_kit::SharedString::from("question-opt-input-1");
                window.find((id, 1_usize)).bounds().center()
            })
            .expect("mounted window");
        dock.travel(cx, point(px(5.0), px(5.0)), option);
        dock.press_here(cx, option);
        assert!(
            dock.answer(cx).contains("option-1"),
            "{at}: {}",
            dock.answer(cx)
        );
        assert_eq!(dock.prompt(cx), "third", "{at}: the edit is whole");
        dock.show(cx, thread(Asks::Nothing, &QUEUED));
        assert_eq!(dock.prompt(cx), "third", "{at}");
        dock.act(cx, |window, cx| window.press("escape", cx));
        assert_eq!(dock.prompt(cx), "partial answer", "{at}: kept as the draft");

        // An approval answered during the edit gives the top to a question. The edit stays, and
        // the question has the prompt after it.
        let at = format!("a question follows, strip {strip}");
        let dock = Dock::mount(cx, Asks::Both(2), &QUEUED, strip);
        dock.connect(cx);
        assert_eq!(dock.order(cx)[0], "approval:approval-1", "{at}");
        dock.type_text(cx, "a note");
        dock.edit_queued(cx, 4);
        dock.press_on(cx, "approval-accept-req-1");
        assert_eq!(*dock.approved.borrow(), ["approval-1"], "{at}");
        dock.show(cx, thread(Asks::Question(2), &QUEUED));
        assert_eq!(dock.order(cx), ["question:input-1"], "{at}");
        assert_eq!(dock.prompt(cx), "fourth", "{at}");
        dock.act(cx, |window, cx| window.press("escape", cx));
        assert_eq!(dock.prompt(cx), "", "{at}: the question's own answer");
        dock.act(cx, |window, cx| window.input("yes", cx));
        dock.press_on(cx, SEND);
        assert!(dock.answer(cx).contains("yes"), "{at}: {}", dock.answer(cx));
        dock.show(cx, thread(Asks::Nothing, &QUEUED));
        assert_eq!(
            dock.prompt(cx),
            "a note",
            "{at}: the thread's draft is back"
        );
    }
}

/// In the shortest window the terminal under the thread leaves the composer's actions their place,
/// whatever the draft holds, and gives way itself when the two do not fit.
#[gpui_kit::test]
fn the_terminal_drawer_never_covers_the_composers_actions(cx: &mut TestAppContext) {
    /// What the draft holds or what waits over it, and whether the drawer keeps its 280px.
    #[derive(Clone, Copy, Debug)]
    enum Holds {
        File,
        Image,
        ManyFiles,
        Lines,
        Request,
        Queue,
    }
    for (holds, strip, kept) in [
        (Holds::File, false, true),
        (Holds::File, true, false),
        (Holds::Image, false, false),
        (Holds::ManyFiles, false, false),
        (Holds::Lines, false, true),
        (Holds::Request, false, false),
        (Holds::Request, true, false),
        (Holds::Queue, false, true),
    ] {
        let at = format!("{holds:?}, strip {strip}");
        let (asks, queued) = match holds {
            Holds::Request => (Asks::Approval, &QUEUED[..0]),
            Holds::Queue => (Asks::Nothing, &QUEUED[..]),
            _ => (Asks::Nothing, &QUEUED[..0]),
        };
        let dock = Dock::mount(cx, asks, queued, strip);
        dock.connect(cx);
        let composer = cx.read(|cx| dock.chat.read(cx).composer_for_test());
        cx.simulate_window_resize(
            dock.window,
            size(px(1000.0), px(crate::MIN_WINDOW_HEIGHT_PX)),
        );
        let draft = if matches!(holds, Holds::Lines) {
            "one\ntwo\nthree\nfour\nfive"
        } else {
            "a short draft"
        };
        dock.act(cx, |window, cx| {
            dock.chat
                .update(cx, |chat, cx| chat.focus_composer(window, cx));
            composer.update(cx, |composer, cx| {
                composer.set_text_for_test(draft, window, cx);
                let mut stage = |name: &str, mime: &str| {
                    let mut bytes = std::io::Cursor::new(b"synthetic".to_vec());
                    if mime == "image/png" {
                        image::RgbaImage::from_pixel(8, 8, image::Rgba([90, 120, 200, 255]))
                            .write_to(&mut bytes, image::ImageFormat::Png)
                            .expect("a PNG");
                    }
                    composer.stage_image_for_test(name, mime, bytes.into_inner(), window, cx);
                };
                match holds {
                    Holds::File => stage("notes.txt", "text/plain"),
                    Holds::Image => stage("shot.png", "image/png"),
                    Holds::ManyFiles => {
                        for n in 0..8 {
                            stage(&format!("a-file-with-a-long-name-{n}.txt"), "text/plain");
                        }
                    }
                    Holds::Lines | Holds::Request | Holds::Queue => {}
                }
            });
        });
        let files = |cx: &mut TestAppContext| {
            cx.read(|cx| composer.read(cx).attachment_states_for_test())
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        let staged = files(cx);

        // Everything is whole over the drawer, and the pointer at Send is on Send.
        let fits = |cx: &mut TestAppContext, step: &str| {
            let at = format!("{at}, {step}");
            let drawer = dock.must(cx, "terminal-drawer");
            let card = dock.must(cx, "chat-composer-card");
            let tools = dock.must(cx, "chat-composer-actions");
            let below = if strip { 40.0 } else { 3.5 };
            assert!(
                f32::from(drawer.top() - card.bottom()) >= below - 0.5,
                "{at}: {card:?} over {drawer:?}"
            );
            assert!(card.top() >= px(44.0), "{at}: {card:?} under the header");
            assert!(tools.bottom() < card.bottom() && tools.top() > card.top());
            assert_eq!(dock.prompt(cx), draft, "{at}");
            assert_eq!(files(cx), staged, "{at}");
            drawer
        };
        dock.act(cx, |window, cx| window.press("cmd-j", cx));
        let drawer = fits(cx, "opened");
        assert_eq!(
            f32::from(drawer.size.height) == 280.0,
            kept,
            "{at}: {drawer:?}"
        );

        // Dragged up as far as it goes and back down, then closed and opened again.
        for (step, by) in [("dragged up", -200.0), ("dragged down", 300.0)] {
            let from = point(drawer.center().x, dock.must(cx, "terminal-drawer").top());
            dock.act(cx, |window, cx| {
                window.drag(from, from + point(px(0.0), px(by)), cx);
            });
            fits(cx, step);
        }
        dock.act(cx, |window, cx| window.press("cmd-j", cx));
        assert!(dock.find(cx, "terminal-drawer").is_none(), "{at}: closed");
        assert_eq!(dock.prompt(cx), draft, "{at}");
        assert_eq!(files(cx), staged, "{at}");
        dock.act(cx, |window, cx| window.press("cmd-j", cx));
        fits(cx, "opened again");
    }
}

/// The case as it is met: a short draft with a text file, the drawer open at its default. A click
/// on Send sends the message.
#[gpui_kit::test]
fn send_over_the_default_terminal_drawer_sends_a_draft_with_a_file(cx: &mut TestAppContext) {
    let dock = Dock::mount(cx, Asks::Nothing, &[], false);
    dock.connect(cx);
    let composer = cx.read(|cx| dock.chat.read(cx).composer_for_test());
    cx.simulate_window_resize(
        dock.window,
        size(px(1000.0), px(crate::MIN_WINDOW_HEIGHT_PX)),
    );
    let file = std::env::temp_dir().join(format!("conn-gpui-drawer-{}.txt", std::process::id()));
    std::fs::write(&file, b"synthetic").expect("write temp file");
    dock.type_text(cx, "with a file");
    dock.act(cx, |window, cx| {
        composer.update(cx, |composer, cx| {
            composer.attach_paths(vec![file.clone()], window, cx);
        });
    });
    for _ in 0..200 {
        cx.run_until_parked();
        let states = cx.read(|cx| composer.read(cx).attachment_states_for_test());
        if states.iter().all(|(_, state)| state.starts_with("ready:")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = std::fs::remove_file(&file);
    dock.act(cx, |window, cx| window.press("cmd-j", cx));
    assert_eq!(
        f32::from(dock.must(cx, "terminal-drawer").size.height),
        280.0
    );
    let sent = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        let sent = Rc::clone(&sent);
        cx.subscribe(&dock.chat, move |_, event: &ChatEvent, _| {
            if let ChatEvent::Send {
                text, attachments, ..
            } = event
            {
                sent.borrow_mut().push((text.clone(), attachments.len()));
            }
        })
        .detach();
    });
    dock.press_on(cx, "chat-composer-send");
    assert_eq!(*sent.borrow(), [("with a file".to_owned(), 1)]);
}

/// [`thread`] with its turn over, so the paragraph is the latest message.
fn settled_thread(asks: Asks, queued: &[&str]) -> ThreadState {
    let mut thread = thread(asks, queued);
    thread.working = false;
    thread
        .entries
        .retain(|entry| !matches!(entry, TimelineEntry::Tool { .. }));
    thread
}

/// The shortest window the app allows, with everything it can hold at once.
#[gpui_kit::test]
fn the_shortest_window_keeps_the_actions_the_request_and_the_latest_message(
    cx: &mut TestAppContext,
) {
    let answer = (1..=8)
        .map(|n| format!("answer line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    for (width, queued) in [
        (TEST_WINDOW_WIDTH, &QUEUED[..0]),
        (crate::MIN_WINDOW_WIDTH_PX, &QUEUED[..0]),
        (TEST_WINDOW_WIDTH, &QUEUED[..]),
    ] {
        let at = format!("{width}px, {} queued", queued.len());
        let dock = Dock::mount(cx, Asks::Question(6), queued, true);
        let composer = cx.read(|cx| dock.chat.read(cx).composer_for_test());
        dock.act(cx, |window, cx| {
            dock.chat
                .update(cx, |chat, cx| chat.focus_composer(window, cx));
            composer.update(cx, |composer, cx| {
                composer.set_text_for_test(&answer, window, cx)
            });
        });
        let tall = dock.must(cx, "chat-composer-card");
        // The approval comes while the question is being answered.
        dock.show(cx, settled_thread(Asks::Both(6), queued));
        cx.simulate_window_resize(
            dock.window,
            size(px(width), px(crate::MIN_WINDOW_HEIGHT_PX)),
        );
        settle_timeline(cx, dock.window);
        assert_eq!(
            dock.order(cx),
            ["question:input-1", "approval:approval-1"],
            "{at}"
        );

        let column = dock.must(cx, "conn-chat-column");
        let card = dock.must(cx, "chat-composer-card");
        let strip = dock.must(cx, "composer-context-strip");
        let panel = dock.must(cx, QUESTION);
        let submit = dock.must(cx, "question-submit-input-1");
        let tools = dock.must(cx, "chat-composer-actions");
        // Top to bottom, inside the thread, with nothing on top of anything.
        assert!(
            panel.top() > column.top() + px(44.0 + 40.0),
            "{at}: room for a message over {panel:?}"
        );
        assert!(panel.contains(&submit.center()) && submit.bottom() < panel.bottom());
        assert!(panel.bottom() < card.top(), "{at}: {panel:?} over {card:?}");
        assert!(tools.top() > card.top() && tools.bottom() < card.bottom());
        assert!(strip.top() >= card.bottom(), "{at}: {strip:?}");
        assert!(
            strip.bottom() <= column.bottom() - px(4.0),
            "{at}: {strip:?} in {column:?}"
        );
        assert!(card.size.height < tall.size.height, "{at}: fewer lines");
        assert_eq!(dock.prompt(cx), answer, "{at}: the answer is whole");

        // The caret's line shows, and the first line is a scroll away.
        use gpui_kit::EntityInputHandler as _;
        let textarea = cx.read(|cx| composer.read(cx).textarea_for_test());
        let caret_shows = |cx: &mut TestAppContext, what: &str| {
            let (text, visible) = cx.read(|cx| composer.read(cx).textarea_bounds_for_test(cx));
            let text = text.expect("laid out");
            let mut caret = None;
            dock.act(cx, |window, cx| {
                textarea.update(cx, |input, cx| {
                    let at = input
                        .selected_text_range(true, window, cx)
                        .expect("a caret")
                        .range;
                    caret = input.bounds_for_range(at, text, window, cx);
                });
            });
            let caret = caret.expect("the caret is laid out");
            assert!(
                caret.top() >= visible.top() - px(1.0)
                    && caret.bottom() <= visible.bottom() + px(1.0),
                "{at}, {what}: {caret:?} in {visible:?}"
            );
        };
        dock.act(cx, |window, cx| {
            window.press("cmd-down", cx);
            window.input("!", cx);
        });
        assert_eq!(dock.prompt(cx), format!("{answer}!"), "{at}");
        caret_shows(cx, "at the end");
        dock.act(cx, |window, cx| window.press("cmd-up", cx));
        caret_shows(cx, "at the start");

        // The rest of the question scrolls in what is left of it.
        let last_option = |cx: &mut TestAppContext| {
            cx.update_window(dock.window, |_, window, _| {
                let id = gpui_kit::SharedString::from("question-opt-input-1");
                window.find((id, 5_usize)).bounds()
            })
            .expect("mounted window")
        };
        let before = last_option(cx);
        assert!(before.top() > submit.top(), "{at}: {before:?} further down");
        let body = point(panel.center().x, panel.top() + px(60.0));
        dock.act(cx, |window, cx| {
            window.pointer_move(body, None, cx);
            window.dispatch_event(
                gpui_kit::InputEvent::to_platform_input(gpui_kit::ScrollEvent {
                    position: body,
                    delta: ScrollDelta::Pixels(point(px(0.0), submit.top() - before.bottom())),
                    ..Default::default()
                }),
                cx,
            );
        });
        let option = last_option(cx);
        assert!(
            option.bottom() > panel.top() + px(40.0) && option.bottom() <= submit.top(),
            "{at}: {option:?} in {panel:?}"
        );

        // The end of the latest message stands over the request.
        dock.act(cx, |_, cx| {
            dock.chat.update(cx, |chat, cx| chat.scroll_to_latest(cx));
        });
        let stack = dock.must(cx, "request-stack");
        let latest = dock.must(cx, LAST);
        assert!(
            latest.bottom() <= stack.top() && latest.bottom() >= column.top() + px(44.0 + LINE_INK),
            "{at}: {latest:?} over {stack:?}"
        );

        // A taller window gives the lines back.
        cx.simulate_window_resize(
            dock.window,
            size(px(TEST_WINDOW_WIDTH), px(TEST_WINDOW_HEIGHT)),
        );
        settle_timeline(cx, dock.window);
        assert_eq!(
            dock.must(cx, "chat-composer-card").size.height,
            tall.size.height,
            "{at}"
        );
        assert_eq!(dock.prompt(cx), format!("{answer}!"), "{at}");
    }
}
