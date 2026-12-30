//! What waits for an answer, the closed queue and the composer share the bottom of the thread. At
//! rest none covers another, and the messages behind them take no press in the space between them.
//! In the shortest window the terminal, the request's body and the prompt's lines give way; the
//! actions and the end of the latest message keep their place.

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
    window: AnyWindowHandle,
    app: Entity<ConnMacApp>,
    chat: Entity<ChatView>,
}

impl Dock {
    fn mount(cx: &mut TestAppContext, asks: Asks, queued: &[&str], strip: bool) -> Self {
        let (window, app) = mount_app(cx);
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let dock = Self { window, app, chat };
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

/// What is typed around a request is the thread's and the queue's as ever: a layout change ends no
/// edit in another way. A revision of a queued message typed after a question went, with its file,
/// is there after a switch away and back, and a note under an approval is what a restart restores.
#[gpui_kit::test]
fn a_queued_edit_beside_a_request_loses_no_text(cx: &mut TestAppContext) {
    let edit = |dock: &Dock, cx: &mut TestAppContext, more: &'static str| {
        super::queue_tray::click(cx, dock.window, more);
        super::queue_tray::click(cx, dock.window, "chat-queue-menu-0");
    };
    // The question goes during the edit. The revision is typed after it.
    let dock = Dock::mount(cx, Asks::Nothing, &QUEUED, false);
    dock.connect(cx);
    dock.type_text(cx, "an earlier draft");
    dock.show(cx, thread(Asks::Question(2), &QUEUED));
    dock.type_text(cx, "my answer");
    edit(&dock, cx, "chat-queue-more-1-q-2");
    assert_eq!(dock.prompt(cx), "second");
    dock.show(cx, thread(Asks::Nothing, &QUEUED));
    dock.type_text(cx, " a revision");
    let composer = cx.read(|cx| dock.chat.read(cx).composer_for_test());
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, b"synthetic").expect("write temp file");
    dock.act(cx, |window, cx| {
        composer.update(cx, |composer, cx| {
            composer.attach_paths(vec![file], window, cx)
        });
    });
    let typed = dock.prompt(cx);
    assert!(typed.contains("a revision"), "{typed}");
    let mut other = thread(Asks::Nothing, &[]);
    other.thread_id = "thread-other".to_owned();
    cx.update(|cx| {
        dock.app.update(cx, |app, cx| {
            app.set_thread_for_test("thread-other".to_owned(), other, cx);
        });
    });
    settle_timeline(cx, dock.window);
    assert_eq!(dock.prompt(cx), "");
    dock.show(cx, thread(Asks::Nothing, &QUEUED));
    let back = dock.prompt(cx);
    assert!(
        back.contains("a revision") && back.contains("an earlier draft"),
        "{back}"
    );
    let files = cx.read(|cx| composer.read(cx).attachment_states_for_test());
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(
        cx.read(|cx| dock.chat.read(cx).pending_sends_for_test())
            .is_empty()
    );

    // An approval gives way to a question during an unchanged edit. A restart now keeps the note.
    let dock = Dock::mount(cx, Asks::Approval, &QUEUED, false);
    dock.type_text(cx, "a note");
    edit(&dock, cx, "chat-queue-more-3-q-4");
    assert_eq!(dock.prompt(cx), "fourth");
    dock.show(cx, thread(Asks::Question(2), &QUEUED));
    let saved = cx.read(|cx| dock.chat.read(cx).saved_thread_drafts(cx));
    let saved: Vec<_> = saved
        .into_iter()
        .filter(|(id, _)| id == THREAD)
        .map(|(_, draft)| draft.text)
        .collect();
    assert_eq!(saved, ["a note"]);
    // The edit outlives the question too, and its Cancel gives the note back.
    dock.show(cx, thread(Asks::Nothing, &QUEUED));
    assert_eq!(dock.prompt(cx), "fourth");
    dock.act(cx, |window, cx| window.press("escape", cx));
    assert_eq!(dock.prompt(cx), "a note");
}

/// In the shortest window the terminal under the thread gives way to the composer and the end of
/// the latest message. Scrolled up, Latest shows that end, and Send sends over the terminal. The
/// height kept for the terminal shows again once there is room.
#[gpui_kit::test]
fn the_terminal_drawer_gives_way_to_the_composer_and_the_latest_message(cx: &mut TestAppContext) {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Holds {
        Text,
        File,
        Image,
        ManyFiles,
    }
    for holds in [Holds::File, Holds::Text, Holds::Image, Holds::ManyFiles] {
        let dock = Dock::mount(cx, Asks::Nothing, &[], false);
        dock.show(cx, settled_thread(Asks::Nothing, &[]));
        dock.connect(cx);
        let composer = cx.read(|cx| dock.chat.read(cx).composer_for_test());
        let resize = |cx: &mut TestAppContext, height: f32| {
            cx.simulate_window_resize(dock.window, size(px(1000.0), px(height)));
            settle_timeline(cx, dock.window);
        };
        resize(cx, crate::MIN_WINDOW_HEIGHT_PX);
        dock.type_text(cx, "a short draft");

        let dir = tempfile::tempdir().expect("temp dir");
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(8, 8, image::Rgba([90, 120, 200, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("a PNG");
        let png = png.into_inner();
        let files: Vec<(String, &[u8])> = match holds {
            Holds::Text => Vec::new(),
            Holds::File => vec![("notes.txt".to_owned(), b"synthetic")],
            Holds::Image => vec![("shot.png".to_owned(), &png)],
            Holds::ManyFiles => (0..4)
                .map(|n| {
                    (
                        format!("a-file-with-a-long-name-{n}.txt"),
                        &b"synthetic"[..],
                    )
                })
                .collect(),
        };
        let paths: Vec<_> = files
            .iter()
            .map(|(name, bytes)| {
                let path = dir.path().join(name);
                std::fs::write(&path, bytes).expect("write temp file");
                path
            })
            .collect();
        dock.act(cx, |window, cx| {
            composer.update(cx, |composer, cx| composer.attach_paths(paths, window, cx));
        });
        let states =
            |cx: &mut TestAppContext| cx.read(|cx| composer.read(cx).attachment_states_for_test());
        for _ in 0..300 {
            cx.run_until_parked();
            if states(cx)
                .iter()
                .all(|(_, state)| state.starts_with("ready:"))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let staged = states(cx);
        assert_eq!(staged.len(), files.len(), "{holds:?}");

        let check = |cx: &mut TestAppContext, step: &str| {
            let at = format!("{holds:?}, {step}");
            let drawer = dock.must(cx, "terminal-drawer");
            let card = dock.must(cx, "chat-composer-card");
            let tools = dock.must(cx, "chat-composer-actions");
            assert!(
                f32::from(drawer.top() - card.bottom()) >= 3.0,
                "{at}: {card:?} and its gap over {drawer:?}"
            );
            assert!(tools.bottom() < card.bottom() && tools.top() > card.top());
            assert!(drawer.size.height >= px(180.0), "{at}: {drawer:?}");

            // Scrolled up, Latest is in the thread, and shows the end of the last message.
            dock.act(cx, |_, cx| {
                dock.chat.update(cx, |chat, cx| {
                    chat.scroll_timeline_by_for_test(-400.0, cx);
                });
            });
            let latest = dock.must(cx, "chat-scroll-to-bottom");
            assert!(
                latest.top() >= px(44.0) && latest.bottom() <= card.top(),
                "{at}: {latest:?} over {card:?}"
            );
            dock.act(cx, |window, cx| window.click("chat-scroll-to-bottom", cx));
            let text = dock.must(cx, LAST);
            assert!(
                text.bottom() >= px(44.0 + LINE_INK) && text.bottom() <= card.top(),
                "{at}: {text:?} over {card:?}"
            );
            assert_eq!(dock.prompt(cx), "a short draft", "{at}");
            assert_eq!(states(cx), staged, "{at}");
            drawer
        };
        dock.act(cx, |window, cx| window.press("cmd-j", cx));
        let drawer = check(cx, "opened");
        for (step, by) in [("dragged up", -200.0), ("dragged down", 300.0)] {
            let from = point(drawer.center().x, dock.must(cx, "terminal-drawer").top());
            dock.act(cx, |window, cx| {
                window.drag(from, from + point(px(0.0), px(by)), cx);
            });
            check(cx, step);
        }
        dock.act(cx, |window, cx| window.press("cmd-j", cx));
        assert!(dock.find(cx, "terminal-drawer").is_none(), "{holds:?}");
        assert_eq!(states(cx), staged, "{holds:?}: closed");
        cx.update(|cx| {
            dock.app
                .update(cx, |app, cx| app.reset_terminal_drawer_height(cx));
        });
        dock.act(cx, |window, cx| window.press("cmd-j", cx));
        let short = check(cx, "opened again");
        assert!(short.size.height < px(280.0), "{holds:?}: {short:?}");
        resize(cx, TEST_WINDOW_HEIGHT);
        let kept = dock.must(cx, "terminal-drawer");
        assert_eq!(kept.size.height, px(280.0), "{holds:?}: room again");
        resize(cx, crate::MIN_WINDOW_HEIGHT_PX);

        // Send is where the pointer finds it.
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
        let send = dock.must(cx, "chat-composer-send").center();
        dock.press_here(cx, send);
        assert_eq!(
            *sent.borrow(),
            [("a short draft".to_owned(), files.len())],
            "{holds:?}"
        );
    }
}

/// The terminal's top edge moves with the pointer from where it stands, also where a short window
/// puts it lower than the height kept for it, and turns back at once past a stop. Only a drag that
/// moves it changes the kept height.
#[gpui_kit::test]
fn the_terminal_drawer_is_dragged_from_where_it_stands(cx: &mut TestAppContext) {
    // The drawer starts a shell, which is read on a thread of its own.
    cx.executor().allow_parking();
    for (with_file, window_px) in [
        (true, crate::MIN_WINDOW_HEIGHT_PX),
        (false, crate::MIN_WINDOW_HEIGHT_PX),
        (true, TEST_WINDOW_HEIGHT),
    ] {
        let at = format!("a file: {with_file}, {window_px}px");
        let dock = Dock::mount(cx, Asks::Nothing, &[], false);
        dock.show(cx, settled_thread(Asks::Nothing, &[]));
        dock.type_text(cx, "a short draft");
        let composer = cx.read(|cx| dock.chat.read(cx).composer_for_test());
        if with_file {
            dock.act(cx, |window, cx| {
                composer.update(cx, |composer, cx| {
                    let bytes = b"synthetic".to_vec();
                    composer.stage_image_for_test("notes.txt", "text/plain", bytes, window, cx);
                });
            });
        }
        let resize = |cx: &mut TestAppContext, height: f32| {
            cx.simulate_window_resize(dock.window, size(px(1000.0), px(height)));
            settle_timeline(cx, dock.window);
        };
        let height =
            |cx: &mut TestAppContext| f32::from(dock.must(cx, "terminal-drawer").size.height);
        // Drawn edges stand on half points.
        let near = |a: f32, b: f32, what: &str| {
            assert!((a - b).abs() <= 0.5, "{at}, {what}: {a}, not {b}");
        };
        // Presses the edge, moves the pointer through `path` (down is positive, from the press)
        // and returns the height after each move.
        let drag = |cx: &mut TestAppContext, path: &[f32]| {
            let edge = dock.must(cx, "terminal-drawer-resize").center();
            dock.act(cx, |window, cx| {
                window.pointer_move(edge, None, cx);
                window.pointer_down(edge, MouseButton::Left, cx);
            });
            let mut heights = Vec::new();
            let mut last = edge;
            for by in path {
                last = edge + point(px(0.0), px(*by));
                dock.act(cx, |window, cx| {
                    window.pointer_move(last, Some(MouseButton::Left), cx);
                });
                heights.push(height(cx));
            }
            dock.act(cx, |window, cx| {
                window.pointer_up(last, MouseButton::Left, cx)
            });
            heights
        };
        resize(cx, window_px);
        dock.act(cx, |window, cx| window.press("cmd-j", cx));
        let shown = height(cx);
        let short = window_px < TEST_WINDOW_HEIGHT;
        assert_eq!(shown < 280.0, short, "{at}: {shown}");
        if with_file && short {
            near(shown, 213.75, "over the draft with its file");
        }

        // Resizing the window, a press without a move and a pull up where there is no room each
        // leave the kept height.
        resize(cx, TEST_WINDOW_HEIGHT);
        near(height(cx), 280.0, "a taller window");
        resize(cx, window_px);
        near(height(cx), shown, "and back");
        drag(cx, &[]);
        if short {
            let heights = drag(cx, &[-40.0]);
            near(heights[0], shown, "no room to go up");
            resize(cx, TEST_WINDOW_HEIGHT);
            near(height(cx), 280.0, "a pull that moved nothing");
            resize(cx, window_px);
        }

        // The first 20px move it 20px, and the thread has them in the same frame.
        let card = dock.must(cx, "chat-composer-card");
        let top = dock.must(cx, "terminal-drawer").top();
        let heights = drag(cx, &[1.0, 20.0]);
        near(heights[0], shown - 1.0, "1px down");
        near(heights[1], shown - 20.0, "20px down");
        near(
            f32::from(dock.must(cx, "terminal-drawer").top() - top),
            20.0,
            "the edge",
        );
        near(
            f32::from(dock.must(cx, "chat-composer-card").bottom() - card.bottom()),
            20.0,
            "the composer follows",
        );
        // It is the kept height now.
        resize(cx, TEST_WINDOW_HEIGHT);
        near(height(cx), shown - 20.0, "kept in a taller window");
        resize(cx, window_px);

        // It stops at 180px, and past it the first move back moves it.
        let heights = drag(cx, &[400.0, 390.0]);
        near(heights[0], 180.0, "the least");
        near(heights[1], 190.0, "back from under the least");
        // The same past the most.
        let heights = drag(cx, &[-700.0, -695.0]);
        near(heights[1], heights[0] - 5.0, "back from over the most");
        if short {
            near(heights[0], shown, "the most in a short window");
        }

        // A double click sets the default back.
        let edge = dock.must(cx, "terminal-drawer-resize").center();
        cx.update_window(dock.window, |_, window, cx| {
            use gpui_kit::InputEvent as _;
            let press = gpui_kit::MouseDownEvent {
                button: MouseButton::Left,
                position: edge,
                modifiers: gpui_kit::Modifiers::default(),
                click_count: 2,
                first_mouse: false,
            };
            window.dispatch_event(press.to_platform_input(), cx);
        })
        .expect("mounted window");
        settle_timeline(cx, dock.window);
        near(height(cx), shown, "the default, as far as it fits");
        resize(cx, TEST_WINDOW_HEIGHT);
        near(height(cx), 280.0, "the default");
        assert_eq!(dock.prompt(cx), "a short draft", "{at}");
    }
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
