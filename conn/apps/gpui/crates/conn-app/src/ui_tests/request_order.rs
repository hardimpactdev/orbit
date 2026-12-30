//! The request stack of the open thread puts an approval before a question, whatever came first.
//! Within a kind the oldest request stays on top, so a new approval never replaces the approval
//! card about to be clicked. Answering the approval shows the next request, and no waiting
//! request is ever dropped. While the user types an answer to the question on top, an approval
//! that arrives waits behind it, so the answer and the card stay put.

use std::cell::RefCell;
use std::rc::Rc;

use conn_state::{PendingRequest, ThreadState, TimelineEntry};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

use super::composer::connect_mock;
use super::queue_tray::{spawn_dispatch_server, working_thread_with_queue};
use super::{kitchen_sink_shell, kitchen_sink_thread, mount_app, press, settle_timeline};
use crate::app::ConnMacApp;
use crate::chat::{ChatEvent, ChatView};

const THREAD: &str = "thread-selected";
const APPROVAL_ENTRY: &str = "approval-1";
const APPROVAL_REQUEST: &str = "req-approval-1";
const LATER_ENTRY: &str = "approval-2";
const LATER_REQUEST: &str = "req-approval-2";
/// The kitchen sink's pending question, and its one sub-question.
const QUESTION_ENTRY: &str = "input-1";
const SUB_QUESTION: &str = "q1";
const CHILD_THREAD: &str = "thread-child";
const CHILD_REQUEST: &str = "req-child-1";

/// The kitchen sink thread with its pending question only.
fn with_question() -> ThreadState {
    let mut thread = kitchen_sink_thread();
    thread
        .entries
        .retain(|entry| !matches!(entry, TimelineEntry::SecretRequest { .. }));
    thread
}

/// The kitchen sink thread with its pending question removed.
fn without_question() -> ThreadState {
    let mut thread = with_question();
    thread
        .entries
        .retain(|entry| !matches!(entry, TimelineEntry::UserInputRequest { .. }));
    thread
}

/// Adds a pending approval at the end of the timeline, so it is the newest entry.
fn add_approval(thread: &mut ThreadState) {
    add_approval_with(thread, APPROVAL_ENTRY, APPROVAL_REQUEST);
}

fn add_approval_with(thread: &mut ThreadState, entry: &str, request: &str) {
    thread.entries.push(TimelineEntry::Approval {
        id: entry.to_owned(),
        title: format!("cargo test -p conn-app # {entry}"),
        detail: Some("command".to_owned()),
    });
    thread
        .approval_requests
        .insert(entry.to_owned(), request.to_owned());
    thread.pending_requests.insert(
        request.to_owned(),
        PendingRequest {
            answerable: true,
            supports_feedback: false,
        },
    );
}

/// The server resolved the approval: its entry stays, but nothing waits for it.
fn resolve_approval(thread: &mut ThreadState) {
    thread.pending_requests.remove(APPROVAL_REQUEST);
}

fn mount(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
    (window, app)
}

/// Shows `thread` as the server's next update of the open thread: a new revision, as every
/// change of its requests brings.
fn show(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, mut thread: ThreadState) {
    static REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    thread.revision = REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test(THREAD.to_owned(), thread, cx);
        });
    });
    cx.run_until_parked();
}

/// The stack, top first, and which panel the window shows on top.
fn stack(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
) -> Vec<String> {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let order = cx.read(|cx| chat.read(cx).request_stack_order_for_test());
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let approval_shown =
            [APPROVAL_REQUEST, LATER_REQUEST, CHILD_REQUEST]
                .iter()
                .any(|request| {
                    window
                        .try_find(format!("approval-accept-{request}"))
                        .is_some()
                });
        let question_shown = window
            .try_find(format!("question-banner-{QUESTION_ENTRY}"))
            .is_some();
        match order.first().map(String::as_str) {
            Some(top) if top.starts_with("approval:") || top.starts_with("child:") => {
                assert!(approval_shown && !question_shown, "{order:?}");
            }
            Some(top) if top.starts_with("question:") => {
                assert!(question_shown && !approval_shown, "{order:?}");
            }
            _ => assert!(!approval_shown && !question_shown, "{order:?}"),
        }
    });
    order
}

fn approval_then_question() -> Vec<String> {
    vec![
        format!("approval:{APPROVAL_ENTRY}"),
        format!("question:{QUESTION_ENTRY}"),
    ]
}

fn composer_text(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> String {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    cx.read(|cx| composer.read(cx).draft_text_for_test(cx))
}

fn add_child_approval(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.set_child_approvals_for_test(CHILD_THREAD, &[CHILD_REQUEST], cx);
        });
    });
    cx.run_until_parked();
}

/// Nobody is answering the question: an approval of the thread, and then one of a child, take
/// the top from it.
#[gpui_kit::test]
fn an_approval_after_a_question_shows_on_top(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    show(cx, &app, with_question());
    assert_eq!(
        stack(cx, window, &app),
        [format!("question:{QUESTION_ENTRY}")]
    );
    assert_eq!(composer_text(cx, &app), "", "no answer is typed");

    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread);
    assert_eq!(stack(cx, window, &app), approval_then_question());

    add_child_approval(cx, &app);
    assert_eq!(
        stack(cx, window, &app),
        [
            format!("approval:{APPROVAL_ENTRY}"),
            format!("child:{CHILD_REQUEST}"),
            format!("question:{QUESTION_ENTRY}"),
        ]
    );
}

/// While the user types an answer, approvals of the thread and of a child that arrive wait
/// behind the question: its card and the answer stay put, and keystrokes and Enter go to the
/// answer. Once it is sent, the approval is on top. The same with the context strip under the
/// composer.
#[gpui_kit::test]
fn an_approval_waits_behind_a_question_being_answered(cx: &mut TestAppContext) {
    for context_strip in [false, true] {
        an_approval_waits(cx, context_strip);
    }
}

/// The stack is as wide as the composer and ends 8px above the queued message that tucks behind
/// it, inside the thread.
fn assert_attached(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
) -> gpui_kit::Bounds<gpui_kit::Pixels> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let card = window.find("chat-composer-card").bounds();
        let stack = window.find("request-stack").bounds();
        assert_eq!(
            (stack.left(), stack.right()),
            (card.left(), card.right()),
            "as wide as the composer"
        );
        let queued = window.find("chat-queue-tray").bounds();
        assert!(queued.top() < card.top() && queued.bottom() > card.top());
        let gap = f32::from(queued.top() - stack.bottom());
        assert!((gap - 8.0).abs() <= 0.5, "{gap}px above the queue");
        assert!(stack.top() >= window.find("chat-timeline-scroll").bounds().top());
        card
    })
    .expect("mounted window")
}

fn an_approval_waits(cx: &mut TestAppContext, context_strip: bool) {
    let (window, app) = mount(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_persist_composer_context_strip(context_strip, cx);
        });
    });
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    show(cx, &app, with_question());
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.input("headless", cx);
        window.render_frame(cx);
    });
    assert_eq!(composer_text(cx, &app), "headless");
    let composer = assert_attached(cx, window);

    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread);
    let answering = || {
        vec![
            format!("question:{QUESTION_ENTRY}"),
            format!("approval:{APPROVAL_ENTRY}"),
        ]
    };
    assert_eq!(stack(cx, window, &app), answering());
    assert_eq!(composer_text(cx, &app), "headless");

    add_child_approval(cx, &app);
    let mut with_child = answering();
    with_child.push(format!("child:{CHILD_REQUEST}"));
    assert_eq!(stack(cx, window, &app), with_child);
    assert_eq!(composer_text(cx, &app), "headless");

    assert_eq!(
        assert_attached(cx, window),
        composer,
        "what waits behind the question does not move the prompt"
    );

    // More keystrokes go to the answer, and Enter sends it as the question's answer.
    let _ = cx.update_window(window, |_, window, cx| {
        window.input(" please", cx);
        window.render_frame(cx);
    });
    assert_eq!(composer_text(cx, &app), "headless please");
    assert_eq!(stack(cx, window, &app), with_child);
    press(cx, window, "enter");
    cx.run_until_parked();
    let answer = cx.read(|cx| {
        chat.read(cx)
            .question_answer_for_test(QUESTION_ENTRY, SUB_QUESTION)
    });
    assert!(
        answer
            .as_deref()
            .is_some_and(|answer| answer.contains("headless please")),
        "Enter answers the question: {answer:?}"
    );
    assert_eq!(composer_text(cx, &app), "");
    assert!(
        cx.read(|cx| chat.read(cx).pending_sends_for_test())
            .is_empty(),
        "Enter sent no message"
    );

    // The answer is sent: approvals are on top again, and nothing was dropped.
    assert_eq!(
        stack(cx, window, &app),
        [
            format!("approval:{APPROVAL_ENTRY}"),
            format!("child:{CHILD_REQUEST}"),
            format!("question:{QUESTION_ENTRY}"),
        ]
    );
    assert_eq!(assert_attached(cx, window), composer);

    // The server takes the answer and the approval is resolved: the child's is left, and the
    // prompt still has the keyboard.
    let mut thread = without_question();
    add_approval(&mut thread);
    resolve_approval(&mut thread);
    show(cx, &app, thread);
    add_child_approval(cx, &app);
    assert_eq!(stack(cx, window, &app), [format!("child:{CHILD_REQUEST}")]);
    assert_eq!(assert_attached(cx, window), composer);
    let _ = cx.update_window(window, |_, window, cx| {
        window.input("next", cx);
        window.render_frame(cx);
    });
    assert_eq!(composer_text(cx, &app), "next");
}

#[gpui_kit::test]
fn an_approval_before_a_question_stays_on_top(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    let mut thread = without_question();
    add_approval(&mut thread);
    show(cx, &app, thread);
    assert_eq!(
        stack(cx, window, &app),
        [format!("approval:{APPROVAL_ENTRY}")]
    );

    // The question arrives later and waits behind the approval.
    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread);
    assert_eq!(stack(cx, window, &app), approval_then_question());
}

#[gpui_kit::test]
fn answering_the_approval_shows_the_question_and_drops_nothing(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    show(cx, &app, with_question());
    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread.clone());
    // Both wait: the approval on top, the question behind it as one back layer.
    assert_eq!(stack(cx, window, &app), approval_then_question());
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    assert_eq!(cx.read(|cx| chat.read(cx).request_stack_for_test()), (2, 1));

    resolve_approval(&mut thread);
    show(cx, &app, thread.clone());
    assert_eq!(
        stack(cx, window, &app),
        [format!("question:{QUESTION_ENTRY}")]
    );
    assert_eq!(cx.read(|cx| chat.read(cx).request_stack_for_test()), (1, 0));

    // Answering the question empties the stack.
    for entry in &mut thread.entries {
        if let TimelineEntry::UserInputRequest { pending, .. } = entry {
            *pending = false;
        }
    }
    show(cx, &app, thread);
    assert!(stack(cx, window, &app).is_empty());
}

#[gpui_kit::test]
fn a_new_approval_never_replaces_the_approval_on_top(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread.clone());
    assert_eq!(stack(cx, window, &app), approval_then_question());

    // A second approval arrives while the first one shows: it waits behind it.
    add_approval_with(&mut thread, LATER_ENTRY, LATER_REQUEST);
    show(cx, &app, thread.clone());
    assert_eq!(
        stack(cx, window, &app),
        [
            format!("approval:{APPROVAL_ENTRY}"),
            format!("approval:{LATER_ENTRY}"),
            format!("question:{QUESTION_ENTRY}"),
        ]
    );
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find(format!("approval-accept-{LATER_REQUEST}"))
                .is_none(),
            "the newer approval stays behind the one on top"
        );
    });

    // Answering the first shows the second, then the question.
    resolve_approval(&mut thread);
    show(cx, &app, thread.clone());
    assert_eq!(
        stack(cx, window, &app),
        [
            format!("approval:{LATER_ENTRY}"),
            format!("question:{QUESTION_ENTRY}"),
        ]
    );
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find(format!("approval-accept-{LATER_REQUEST}"))
                .is_some()
        );
    });
    thread.pending_requests.remove(LATER_REQUEST);
    show(cx, &app, thread);
    assert_eq!(
        stack(cx, window, &app),
        [format!("question:{QUESTION_ENTRY}")]
    );
}

/// A child's approval that arrives while the user types a prompt is held, like the thread's own,
/// so the next keystroke or Enter never lands on a card they have not seen.
#[gpui_kit::test]
fn a_childs_approval_is_held_while_the_user_types_a_prompt(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    show(cx, &app, without_question());
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.input("refactor the loader", cx);
        window.render_frame(cx);
    });
    add_child_approval(cx, &app);
    assert!(stack(cx, window, &app).is_empty(), "held while typing");
    assert_eq!(composer_text(cx, &app), "refactor the loader");
}

/// The messages queued in [`queued_thread`], first in line first.
const QUEUED: [&str; 4] = ["first", "second", "third", "fourth"];
/// The run of the last of them, the one the tests edit.
pub(super) const EDITED_RUN: &str = "run-q-4";

/// A running turn with four queued messages that waits for an answer, an approval, both or none.
pub(super) fn queued_thread(question: bool, approval: bool) -> ThreadState {
    let mut thread = working_thread_with_queue(&QUEUED);
    if question {
        let asked = with_question()
            .entries
            .into_iter()
            .filter(|entry| matches!(entry, TimelineEntry::UserInputRequest { .. }));
        thread.entries.extend(asked);
    }
    if approval {
        add_approval(&mut thread);
    }
    thread
}

/// Lets the typing guard release the requests that arrived while the user typed.
pub(super) fn pause_typing(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(10));
    cx.run_until_parked();
    settle_timeline(cx, window);
}

/// The open thread of [`queued_thread`], what its view told the app, and the commands its server
/// got.
struct Queued {
    window: AnyWindowHandle,
    app: Entity<ConnMacApp>,
    chat: Entity<ChatView>,
    events: Rc<RefCell<Vec<ChatEvent>>>,
    dispatched: std::sync::mpsc::Receiver<serde_json::Value>,
}

impl Queued {
    fn mount(cx: &mut TestAppContext, context_strip: bool) -> Self {
        cx.executor().allow_parking();
        let (window, app) = mount(cx);
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let events = Rc::new(RefCell::new(Vec::new()));
        let (url, _tags, dispatched) = spawn_dispatch_server();
        let addr = url.socket_addrs(|| None).expect("a loopback address")[0];
        let connection = connect_mock(addr);
        cx.update(|cx| {
            let events = Rc::clone(&events);
            cx.subscribe(&chat, move |_, event: &ChatEvent, _| {
                events.borrow_mut().push(event.clone());
            })
            .detach();
            app.update(cx, |app, cx| {
                app.set_persist_composer_context_strip(context_strip, cx);
            });
            chat.update(cx, |chat, cx| chat.set_connection(Some(connection), cx));
        });
        Self {
            window,
            app,
            chat,
            events,
            dispatched,
        }
    }

    fn show(&self, cx: &mut TestAppContext, question: bool, approval: bool) {
        show(cx, &self.app, queued_thread(question, approval));
        settle_timeline(cx, self.window);
    }

    fn act(
        &self,
        cx: &mut TestAppContext,
        act: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App),
    ) {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            act(window, cx);
        })
        .expect("mounted window");
        settle_timeline(cx, self.window);
    }

    /// Types `text` where the keyboard is.
    fn input(&self, cx: &mut TestAppContext, text: &str) {
        self.act(cx, |window, cx| window.input(text, cx));
    }

    fn focus_prompt(&self, cx: &mut TestAppContext) {
        self.act(cx, |window, cx| {
            self.chat
                .update(cx, |chat, cx| chat.focus_composer(window, cx));
        });
    }

    fn edit_the_fourth(&self, cx: &mut TestAppContext) {
        self.act(cx, |window, cx| {
            self.chat.update(cx, |chat, cx| {
                chat.edit_queued_run_for_test(EDITED_RUN, window, cx);
            });
            // Edit leaves the caret at the start.
            window.press("cmd-down", cx);
        });
        assert_eq!(self.prompt(cx), "fourth");
    }

    /// Lets the typing guard release the requests that arrived while the user typed.
    fn pause_typing(&self, cx: &mut TestAppContext) {
        pause_typing(cx, self.window);
    }

    fn approve(&self, cx: &mut TestAppContext) {
        self.act(cx, |_, cx| {
            self.chat.update(cx, |chat, cx| {
                chat.accept_approval_for_test(APPROVAL_ENTRY, cx);
            });
        });
    }

    fn send_answer(&self, cx: &mut TestAppContext) {
        self.act(cx, |window, cx| {
            self.chat.update(cx, |chat, cx| {
                chat.send_answer_for_test(QUESTION_ENTRY, window, cx);
            });
        });
    }

    fn prompt(&self, cx: &mut TestAppContext) -> String {
        composer_text(cx, &self.app)
    }

    /// The editor has the keyboard, and the edit is still open on the fourth message.
    fn assert_editing(&self, cx: &mut TestAppContext, text: &str, at: &str) {
        assert_eq!(self.prompt(cx), text, "{at}: the edit is whole");
        let editing = cx.read(|cx| self.chat.read(cx).editing_queued_run_id_for_test());
        assert_eq!(editing.as_deref(), Some(EDITED_RUN), "{at}: still editing");
        let focused = cx
            .update_window(self.window, |_, window, cx| {
                self.chat.read(cx).spike_input_focused(window, cx)
            })
            .expect("mounted window");
        assert!(focused, "{at}: the editor keeps the keyboard");
        assert!(self.saved().is_empty(), "{at}: nothing saved the edit");
    }

    /// The texts of the queued messages saved so far.
    fn saved(&self) -> Vec<String> {
        self.events
            .borrow()
            .iter()
            .filter_map(|event| match event {
                ChatEvent::EditQueuedMessage { run_id, text, .. } => {
                    assert_eq!(run_id, EDITED_RUN);
                    Some(text.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// Every answer to the question that reached the server since the last call.
    fn answers(&self, cx: &mut TestAppContext) -> Vec<String> {
        let mut answers = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
        while std::time::Instant::now() < deadline {
            cx.run_until_parked();
            if let Ok(command) = self
                .dispatched
                .recv_timeout(std::time::Duration::from_millis(20))
            {
                assert_eq!(command["requestId"], "req-input-1", "{command}");
                answers.push(command["answers"][SUB_QUESTION].to_string());
            }
        }
        answers
    }

    fn sent_a_message(&self, cx: &mut TestAppContext) -> bool {
        let pending = cx.read(|cx| !self.chat.read(cx).pending_sends_for_test().is_empty());
        pending
            || self
                .events
                .borrow()
                .iter()
                .any(|event| matches!(event, ChatEvent::Send { .. }))
    }
}

/// A queued message being edited has the prompt, and the request above it is still its own: the
/// panel's Send sends the answer typed before the edit, an option takes nothing from the edit,
/// and Approve approves. Only Enter saves the edit, and Escape gives back the draft of what
/// shows by then.
#[gpui_kit::test]
fn a_queued_edit_leaves_the_request_to_itself(cx: &mut TestAppContext) {
    for context_strip in [false, true] {
        send_answers_beside_an_edit(cx, context_strip);
        an_option_answers_beside_an_edit(cx, context_strip);
        a_question_follows_an_approval_beside_an_edit(cx, context_strip);
    }
}

fn send_answers_beside_an_edit(cx: &mut TestAppContext, context_strip: bool) {
    use gpui_kit::EntityInputHandler as _;
    let at = format!("send, strip {context_strip}");
    let queued = Queued::mount(cx, context_strip);
    queued.show(cx, true, false);
    queued.focus_prompt(cx);
    queued.input(cx, "partial answer");
    queued.edit_the_fourth(cx);
    queued.input(cx, "!");
    queued.assert_editing(cx, "fourth!", &at);

    // An approval that arrives during the edit still waits behind the answer typed before it.
    queued.show(cx, true, true);
    assert_eq!(
        stack(cx, queued.window, &queued.app)[0],
        format!("question:{QUESTION_ENTRY}"),
        "{at}"
    );

    // Send sends that answer, once, and nothing of the edit. The input method keeps what it is
    // composing, also when the question goes and the approval takes its place.
    let textarea = cx.read(|cx| {
        let composer = queued.chat.read(cx).composer_for_test();
        composer.read(cx).textarea_for_test()
    });
    queued.act(cx, |window, cx| {
        textarea.update(cx, |input, cx| {
            input.replace_and_mark_text_in_range(None, "にほん", None, window, cx);
        });
    });
    let marked = |cx: &mut TestAppContext| {
        cx.update_window(queued.window, |_, window, cx| {
            textarea.update(cx, |input, cx| input.marked_text_range(window, cx))
        })
        .expect("mounted window")
    };
    let composing = marked(cx);
    assert!(composing.is_some(), "{at}");
    queued.send_answer(cx);
    queued.send_answer(cx);
    let answers = queued.answers(cx);
    assert_eq!(answers.len(), 1, "{at}: {answers:?}");
    assert!(answers[0].contains("partial answer"), "{at}: {answers:?}");
    assert!(!answers[0].contains("fourth"), "{at}: {answers:?}");
    queued.assert_editing(cx, "fourth!にほん", &at);

    queued.show(cx, false, true);
    assert_eq!(
        stack(cx, queued.window, &queued.app),
        [format!("approval:{APPROVAL_ENTRY}")],
        "{at}"
    );
    assert_eq!(marked(cx), composing, "{at}: still composing");
    queued.act(cx, |window, cx| {
        textarea.update(cx, |input, cx| {
            input.replace_text_in_range(None, "日本", window, cx);
        });
    });
    queued.assert_editing(cx, "fourth!日本", &at);

    // Approve approves and leaves the edit, with its selection, to the keyboard.
    queued.act(cx, |window, cx| window.press("cmd-a", cx));
    let selection = cx.read(|cx| textarea.read(cx).selected_range());
    assert!(!selection.is_empty(), "{at}");
    queued.approve(cx);
    let approved = ChatEvent::Approval {
        entry_id: APPROVAL_ENTRY.to_owned(),
        decision: "accept".to_owned(),
    };
    let approvals = queued
        .events
        .borrow()
        .iter()
        .filter(|event| **event == approved)
        .count();
    assert_eq!(approvals, 1, "{at}");
    queued.show(cx, false, false);
    queued.assert_editing(cx, "fourth!日本", &at);
    assert_eq!(
        cx.read(|cx| textarea.read(cx).selected_range()),
        selection,
        "{at}"
    );

    // Enter, and only Enter, saves the edit. The answer was sent, so no draft is left.
    queued.act(cx, |window, cx| window.press("enter", cx));
    assert_eq!(queued.saved(), ["fourth!日本"], "{at}");
    assert_eq!(queued.prompt(cx), "", "{at}");
    assert!(queued.answers(cx).is_empty(), "{at}: no second answer");
    assert!(!queued.sent_a_message(cx), "{at}");
}

fn an_option_answers_beside_an_edit(cx: &mut TestAppContext, context_strip: bool) {
    let at = format!("an option, strip {context_strip}");
    let queued = Queued::mount(cx, context_strip);
    queued.show(cx, false, false);
    queued.focus_prompt(cx);
    queued.input(cx, "a note");
    queued.show(cx, true, false);
    queued.pause_typing(cx);
    queued.input(cx, "partial answer");
    queued.edit_the_fourth(cx);
    let order = cx.read(|cx| queued.chat.read(cx).queue_tray_run_ids_for_test());
    queued.act(cx, |window, cx| {
        let id = gpui_kit::SharedString::from(format!("question-opt-{QUESTION_ENTRY}"));
        window.click((id, 1_usize), cx);
    });
    let answer = cx.read(|cx| {
        queued
            .chat
            .read(cx)
            .question_answer_for_test(QUESTION_ENTRY, SUB_QUESTION)
    });
    assert!(
        answer
            .as_deref()
            .is_some_and(|answer| answer.contains("headless") && !answer.contains("fourth")),
        "{at}: {answer:?}"
    );
    queued.assert_editing(cx, "fourth", &at);

    // The option moves on by itself and is the one answer. What it replaced follows the note.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    let answers = queued.answers(cx);
    assert_eq!(answers, ["\"headless\""], "{at}");
    queued.show(cx, false, false);
    queued.assert_editing(cx, "fourth", &at);
    assert_eq!(
        cx.read(|cx| queued.chat.read(cx).queue_tray_run_ids_for_test()),
        order,
        "{at}"
    );
    queued.act(cx, |window, cx| window.press("escape", cx));
    let draft = queued.prompt(cx);
    assert!(
        draft.starts_with("a note") && draft.ends_with("partial answer"),
        "{at}: {draft}"
    );
    assert!(!draft.contains("fourth"), "{at}: {draft}");
    assert!(queued.saved().is_empty(), "{at}");
    assert!(!queued.sent_a_message(cx), "{at}");
}

fn a_question_follows_an_approval_beside_an_edit(cx: &mut TestAppContext, context_strip: bool) {
    let at = format!("a question follows, strip {context_strip}");
    let queued = Queued::mount(cx, context_strip);
    queued.show(cx, true, true);
    assert_eq!(
        stack(cx, queued.window, &queued.app),
        approval_then_question(),
        "{at}"
    );
    queued.focus_prompt(cx);
    queued.input(cx, "a note");
    queued.edit_the_fourth(cx);
    queued.approve(cx);
    queued.show(cx, true, false);
    assert_eq!(
        stack(cx, queued.window, &queued.app),
        [format!("question:{QUESTION_ENTRY}")],
        "{at}"
    );
    queued.assert_editing(cx, "fourth", &at);
    // Nothing is typed for the question: its Send has nothing to send.
    queued.send_answer(cx);
    assert!(queued.answers(cx).is_empty(), "{at}");
    queued.assert_editing(cx, "fourth", &at);

    // The prompt is the question's after the edit, then the note's again.
    queued.act(cx, |window, cx| window.press("escape", cx));
    assert_eq!(queued.prompt(cx), "", "{at}: the question's own answer");
    queued.input(cx, "yes");
    queued.send_answer(cx);
    let answers = queued.answers(cx);
    assert_eq!(answers, ["\"yes\""], "{at}");
    queued.show(cx, false, false);
    assert_eq!(queued.prompt(cx), "a note", "{at}");
    assert!(queued.saved().is_empty(), "{at}");
    assert!(!queued.sent_a_message(cx), "{at}");
}

/// A question that takes only a choice has the keyboard for its digits, but not while a queued
/// message is being edited.
#[gpui_kit::test]
fn a_choice_only_question_leaves_the_keyboard_to_a_queued_edit(cx: &mut TestAppContext) {
    let queued = Queued::mount(cx, false);
    queued.show(cx, false, false);
    queued.focus_prompt(cx);
    queued.edit_the_fourth(cx);
    let mut thread = queued_thread(true, false);
    for entry in &mut thread.entries {
        if let TimelineEntry::UserInputRequest { questions, .. } = entry {
            questions[0].allow_custom_answer = false;
        }
    }
    show(cx, &queued.app, thread);
    settle_timeline(cx, queued.window);
    queued.input(cx, "1");
    queued.assert_editing(cx, "fourth1", "a choice-only question");
    let answer = cx.read(|cx| {
        queued
            .chat
            .read(cx)
            .question_answer_for_test(QUESTION_ENTRY, SUB_QUESTION)
    });
    assert!(answer.is_none(), "{answer:?}");
}
