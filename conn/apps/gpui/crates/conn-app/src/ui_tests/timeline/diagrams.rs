//! Mermaid fences in the chat: drawn inline once closed, toggled to source on their own, copied
//! exactly, opened in the diagram viewer and given back on close.

use conn_state::{ItemStatus, ThreadState, TimelineEntry};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, MouseButton, Pixels, Point, TestAppContext, px,
};
use serde_json::json;

use crate::app::ConnMacApp;
use crate::chat::markdown::diagram_key;

use super::super::{kitchen_sink_shell, mount_app, settle_timeline};

const FIRST: &str = "sequenceDiagram
    participant C as Conn Client
    participant S as Conn Server
    participant A as Agent Runtime

    C->>S: Subscribe(threadId, cursor)
    S-->>C: Snapshot(events[0..n])
    C->>S: SendMessage(text)
    S->>A: DispatchTurn(prompt)
    loop Token Stream
        A-->>S: Delta(chunk)
        S-->>C: Frame(coalescedDelta)
    end
    A-->>S: TurnComplete(usage)
    S-->>C: TurnSettled(runId)";

const SECOND: &str = "sequenceDiagram
    participant A as Alpha
    participant B as Beta
    A->>B: Ping <b>&amp;</b>\t tab
    B-->>A: Pong";

const UNSUPPORTED: &str = "classDiagram\n    A <|-- B";

fn fence(body: &str) -> String {
    format!("```mermaid\n{body}\n```")
}

pub(super) fn assistant(id: &str, markdown: String, streaming: bool) -> TimelineEntry {
    TimelineEntry::Assistant {
        id: id.to_owned(),
        markdown,
        streaming,
        created_at: None,
        run_id: None,
        status: if streaming {
            ItemStatus::Running
        } else {
            ItemStatus::Completed
        },
    }
}

pub(super) fn show(
    cx: &mut TestAppContext,
    app: &Entity<ConnMacApp>,
    thread_id: &str,
    entries: Vec<TimelineEntry>,
) {
    let mut thread = ThreadState::new(thread_id.to_owned());
    thread.synchronized = true;
    thread.entries = entries;
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(thread_id.to_owned(), thread, cx);
        });
    });
}

/// Every element labelled `label`, top to bottom.
pub(in crate::ui_tests) fn all_labelled(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    label: &str,
) -> Vec<Point<Pixels>> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let mut found: Vec<_> = window
            .find_all_by_label(label)
            .iter()
            .map(|element| element.bounds().center())
            .collect();
        found.sort_by(|a, b| a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal));
        found
    })
    .expect("mounted window")
}

pub(in crate::ui_tests) fn count(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    label: &str,
) -> usize {
    all_labelled(cx, window, label).len()
}

pub(in crate::ui_tests) fn click_at(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    at: Point<Pixels>,
) {
    cx.update_window(window, |_, window, cx| {
        window.pointer_move(at, None, cx);
        window.render_frame(cx);
        window.pointer_down(at, MouseButton::Left, cx);
        window.pointer_up(at, MouseButton::Left, cx);
        window.render_frame(cx);
    })
    .expect("mounted window");
    cx.run_until_parked();
}

pub(in crate::ui_tests) fn click_nth(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    label: &str,
    nth: usize,
) {
    let all = all_labelled(cx, window, label);
    let at = *all
        .get(nth)
        .unwrap_or_else(|| panic!("no element {nth} labelled `{label}` among {}", all.len()));
    click_at(cx, window, at);
}

/// Scrolls the transcript to its first row's top.
pub(super) fn to_top(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    chat: &Entity<crate::chat::ChatView>,
) {
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.set_scroll_top_for_test(
                gpui_kit::ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.0),
                },
                cx,
            );
        });
    });
    settle_timeline(cx, window);
}

pub(in crate::ui_tests) fn clipboard(cx: &mut TestAppContext) -> Option<String> {
    cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
}

/// Two drawn blocks toggle to source on their own; Copy writes each one's exact body, in either
/// view; an unsupported kind stays a plain code block with no toggle.
#[gpui_kit::test]
fn two_diagram_blocks_toggle_on_their_own_and_copy_their_exact_bodies(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let markdown = format!(
        "Two flows:\n\n{}\n\nAnd another:\n\n{}\n\nNot drawn:\n\n{}",
        fence(FIRST),
        fence(SECOND),
        fence(UNSUPPORTED)
    );
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant("m1", markdown, false)],
    );
    settle_timeline(cx, window);
    // The message is taller than the window: start at its top, where both charts show.
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    for key in [diagram_key("m1-b1", FIRST), diagram_key("m1-b3", SECOND)] {
        cx.update(|cx| {
            chat.update(cx, |chat, cx| {
                chat.diagram_page_message_for_test(&key, json!({"height": 160}), cx);
            });
        });
    }
    to_top(cx, window, &chat);

    assert_eq!(count(cx, window, "Mermaid diagram"), 2, "two drawn blocks");
    assert_eq!(count(cx, window, "Show source"), 2);
    assert_eq!(count(cx, window, "Expand diagram"), 2);
    assert_eq!(count(cx, window, "Open diagram viewer"), 2);
    assert_eq!(count(cx, window, "Show diagram"), 0);
    // A drawn chart has no lines to wrap; only the class diagram's code card has Wrap.
    assert_eq!(count(cx, window, "Toggle word wrap"), 1);
    assert_eq!(
        count(cx, window, "Code block (mermaid)"),
        1,
        "the class diagram"
    );

    // The second block's Copy (the second of three cards) copies its body as written.
    click_nth(cx, window, "Copy code", 1);
    assert_eq!(clipboard(cx).as_deref(), Some(SECOND));

    // The first block shows its source; the second stays drawn.
    click_nth(cx, window, "Show source", 0);
    assert_eq!(count(cx, window, "Mermaid diagram"), 1);
    assert_eq!(count(cx, window, "Show diagram"), 1);
    assert_eq!(count(cx, window, "Show source"), 1);
    assert_eq!(count(cx, window, "Code block (mermaid)"), 2);
    assert_eq!(
        count(cx, window, "Toggle word wrap"),
        2,
        "source keeps Wrap"
    );
    to_top(cx, window, &chat);
    click_nth(cx, window, "Copy code", 0);
    assert_eq!(clipboard(cx).as_deref(), Some(FIRST));

    // Wrap on the source keeps working, and the eye draws it again.
    click_nth(cx, window, "Toggle word wrap", 0);
    to_top(cx, window, &chat);
    click_nth(cx, window, "Show diagram", 0);
    assert_eq!(count(cx, window, "Mermaid diagram"), 2);
    assert_eq!(count(cx, window, "Show diagram"), 0);
    let sizes = cx.read(|cx| chat.read(cx).diagram_state_sizes_for_test());
    assert_eq!(sizes.0, 0, "no block left in source");
}

/// A streaming fence stays code, with no preview and no surface, until its closing line
/// arrives; then it draws, and text that streams after it keeps the same block.
#[gpui_kit::test]
fn a_streaming_diagram_stays_source_until_its_fence_closes(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let partial = FIRST.lines().take(6).collect::<Vec<_>>().join("\n");
    for text in [
        "```mermaid\n".to_owned(),
        format!("```mermaid\n{partial}"),
        format!("```mermaid\n{FIRST}\n``"),
    ] {
        show(
            cx,
            &app,
            "thread-selected",
            vec![assistant("m1", text.clone(), true)],
        );
        settle_timeline(cx, window);
        assert_eq!(count(cx, window, "Mermaid diagram"), 0, "{text:?}");
        assert_eq!(count(cx, window, "Open diagram viewer"), 0, "{text:?}");
        assert_eq!(count(cx, window, "Mermaid diagram preview"), 0, "{text:?}");
        assert_eq!(count(cx, window, "Code block (mermaid)"), 1, "{text:?}");
    }
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant("m1", fence(FIRST), true)],
    );
    settle_timeline(cx, window);
    assert_eq!(count(cx, window, "Mermaid diagram"), 1, "closed: drawn");
    let key = diagram_key("m1-b0", FIRST);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.diagram_page_message_for_test(&key, json!({"height": 333}), cx);
        });
    });
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant(
            "m1",
            format!("{}\n\nThat is the flow, and", fence(FIRST)),
            true,
        )],
    );
    settle_timeline(cx, window);
    assert_eq!(count(cx, window, "Mermaid diagram"), 1, "still drawn");
    assert_eq!(
        cx.read(|cx| chat.read(cx).diagram_height_for_test(&key)),
        Some(333.0),
        "the block kept its key while text streamed after it"
    );
}

/// A chart the renderer fails on shows its source, why, and copies exactly; heights from the
/// page stay within the inline bounds and junk messages change nothing.
#[gpui_kit::test]
fn a_diagram_the_renderer_fails_on_stays_readable_copyable_source(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let broken = "sequenceDiagram\n    A->>B: who is A?";
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant("m1", fence(broken), false)],
    );
    settle_timeline(cx, window);
    assert_eq!(count(cx, window, "Mermaid diagram"), 1);
    let key = diagram_key("m1-b0", broken);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.diagram_page_message_for_test(&key, json!({"height": 5}), cx);
            chat.diagram_page_message_for_test(&key, json!({"height": "tall"}), cx);
        });
    });
    assert_eq!(
        cx.read(|cx| chat.read(cx).diagram_height_for_test(&key)),
        Some(120.0)
    );
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.diagram_page_message_for_test(
                &key,
                json!({"error": "Line 2: Declare participant A before using it."}),
                cx,
            );
        });
    });
    settle_timeline(cx, window);
    assert_eq!(count(cx, window, "Mermaid diagram"), 0);
    assert_eq!(
        count(cx, window, "Show source"),
        0,
        "no toggle on a failed chart"
    );
    assert_eq!(count(cx, window, "Code block (mermaid)"), 1);
    assert_eq!(
        count(
            cx,
            window,
            "Couldn't draw this diagram. Line 2: Declare participant A before using it."
        ),
        1
    );
    click_nth(cx, window, "Copy code", 0);
    assert_eq!(clipboard(cx).as_deref(), Some(broken));
}

/// The chart and Expand both open one viewer on the block. The block's inline page goes while
/// it shows, at the same height, so the transcript does not move. Escape and Close give the
/// keyboard back to the block and leave the transcript where it was; it opens again.
#[gpui_kit::test]
fn expanding_a_diagram_opens_one_viewer_and_closing_returns_to_the_block(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let mut entries = vec![assistant("m0", "Intro.".to_owned(), false)];
    entries.push(assistant("m1", fence(FIRST), false));
    for index in 2..30 {
        entries.push(assistant(
            &format!("m{index}"),
            format!("Filler message {index}."),
            false,
        ));
    }
    show(cx, &app, "thread-selected", entries);
    settle_timeline(cx, window);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let key = diagram_key("m1-b0", FIRST);
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.diagram_page_message_for_test(&key, json!({"height": 360}), cx);
        });
    });
    // Bring the block into view.
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.set_scroll_top_for_test(
                gpui_kit::ListOffset {
                    item_ix: 1,
                    offset_in_item: px(0.0),
                },
                cx,
            );
        });
    });
    settle_timeline(cx, window);
    let scroll = cx.read(|cx| chat.read(cx).scroll_top_for_test());
    let block = all_labelled(cx, window, "Mermaid diagram")[0];

    for (opener, closer) in [
        ("Open diagram viewer", "escape"),
        ("Expand diagram", "close"),
        ("Open diagram viewer", "escape"),
    ] {
        click_nth(cx, window, opener, 0);
        let viewer = cx
            .read(|cx| app.read(cx).diagram_viewer_for_test())
            .unwrap_or_else(|| panic!("{opener} opens the viewer"));
        assert_eq!(cx.read(|cx| viewer.read(cx).block().key.clone()), key);
        assert_eq!(
            cx.read(|cx| chat.read(cx).diagram_expanded_for_test()),
            Some(key.clone())
        );
        assert_eq!(count(cx, window, "Diagram viewer"), 1);
        assert_eq!(count(cx, window, "Mermaid diagram canvas"), 1, "one canvas");
        assert_eq!(
            count(cx, window, "Mermaid diagram preview"),
            0,
            "inline page gone"
        );
        assert_eq!(count(cx, window, "Showing in the diagram viewer"), 1);
        assert_eq!(
            all_labelled(cx, window, "Mermaid diagram")[0],
            block,
            "the block keeps its place and size"
        );
        // The canvas reports zoom; the header shows it with Fit.
        cx.update(|cx| {
            viewer.update(cx, |viewer, cx| {
                viewer.page_message_for_test(json!({"zoom": 64}), cx);
            });
        });
        assert_eq!(count(cx, window, "Zoom 64%"), 1);
        assert_eq!(count(cx, window, "Fit diagram"), 1);
        assert_eq!(count(cx, window, "Zoom in"), 1);
        assert_eq!(count(cx, window, "Zoom out"), 1);
        // The scrim takes the wheel: the transcript behind does not scroll.
        cx.update_window(window, |_, window, cx| {
            use gpui_kit::InputEvent as _;
            let wheel = gpui_kit::ScrollEvent {
                position: gpui_kit::point(px(40.0), px(120.0)),
                delta: gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.0), px(-400.0))),
                ..Default::default()
            };
            window.dispatch_event(wheel.to_platform_input(), cx);
            window.render_frame(cx);
        })
        .expect("mounted window");
        assert_eq!(cx.read(|cx| chat.read(cx).scroll_top_for_test()), scroll);
        match closer {
            "escape" => {
                cx.update_window(window, |_, window, cx| {
                    window.key_down("escape", false, cx);
                    window.render_frame(cx);
                })
                .expect("mounted window");
                cx.run_until_parked();
            }
            _ => click_nth(cx, window, "Close diagram", 0),
        }
        assert!(
            cx.read(|cx| app.read(cx).diagram_viewer_for_test())
                .is_none()
        );
        assert_eq!(
            cx.read(|cx| chat.read(cx).diagram_expanded_for_test()),
            None
        );
        settle_timeline(cx, window);
        assert_eq!(count(cx, window, "Diagram viewer"), 0);
        assert_eq!(
            count(cx, window, "Mermaid diagram preview"),
            1,
            "drawn inline again"
        );
        assert_eq!(cx.read(|cx| chat.read(cx).scroll_top_for_test()), scroll);
        assert_eq!(all_labelled(cx, window, "Mermaid diagram")[0], block);
        // The keyboard is back on the block: Enter opens it again.
        if closer == "escape" && opener == "Open diagram viewer" {
            cx.update_window(window, |_, window, cx| {
                window.key_down("enter", false, cx);
                window.render_frame(cx);
            })
            .expect("mounted window");
            assert!(
                cx.read(|cx| app.read(cx).diagram_viewer_for_test())
                    .is_some(),
                "Enter on the focused block opens it"
            );
            click_nth(cx, window, "Close diagram", 0);
        }
    }
}

/// A theme switch draws the viewer's canvas again in the new colours.
#[gpui_kit::test]
fn the_viewer_draws_its_canvas_again_in_a_new_theme(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant("m1", fence(FIRST), false)],
    );
    settle_timeline(cx, window);
    click_nth(cx, window, "Expand diagram", 0);
    let viewer = cx
        .read(|cx| app.read(cx).diagram_viewer_for_test())
        .expect("open viewer");
    let (appearance, before) = cx.read(|cx| viewer.read(cx).canvas_for_test());
    assert_eq!(appearance, conn_theme::Appearance::Dark);
    let light = conn_theme::Tokens::derive(
        &conn_theme::theme_by_id("conn-light").expect("built-in light theme"),
    );
    cx.update(|cx| app.update(cx, |app, cx| app.set_tokens(light, cx)));
    settle_timeline(cx, window);
    let (appearance, after) = cx.read(|cx| viewer.read(cx).canvas_for_test());
    assert_eq!(appearance, conn_theme::Appearance::Light);
    assert_ne!(before.entity_id(), after.entity_id(), "a new page");
    assert_eq!(
        count(cx, window, "Mermaid diagram canvas"),
        1,
        "still one canvas"
    );
}

/// Another thread closes the viewer without handing the keyboard to the gone block, and the
/// chat forgets every diagram toggle, height and failure.
#[gpui_kit::test]
fn a_thread_switch_closes_the_viewer_and_forgets_diagram_state(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant("m1", fence(FIRST), false)],
    );
    settle_timeline(cx, window);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let key = diagram_key("m1-b0", FIRST);
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.diagram_page_message_for_test(&key, json!({"height": 300}), cx);
            chat.toggle_diagram_source_for_test(key.clone(), cx);
            chat.toggle_diagram_source_for_test(key.clone(), cx);
        });
    });
    click_nth(cx, window, "Expand diagram", 0);
    assert!(
        cx.read(|cx| app.read(cx).diagram_viewer_for_test())
            .is_some()
    );
    show(
        cx,
        &app,
        "thread-other",
        vec![assistant("o1", "Other.".to_owned(), false)],
    );
    settle_timeline(cx, window);
    assert!(
        cx.read(|cx| app.read(cx).diagram_viewer_for_test())
            .is_none()
    );
    assert_eq!(count(cx, window, "Diagram viewer"), 0);
    assert_eq!(
        cx.read(|cx| chat.read(cx).diagram_state_sizes_for_test()),
        (0, 0, 0)
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).diagram_expanded_for_test()),
        None
    );
}

/// A long transcript of drawn blocks: rows scrolled out unmount their pages, rows scrolled back
/// mount them again at the height their charts reported, and the timeline stays where it was.
#[gpui_kit::test]
fn recycled_diagram_rows_unmount_offscreen_and_keep_their_heights(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let entries: Vec<_> = (0..40)
        .map(|index| {
            let body = format!("sequenceDiagram\n    participant A\n    A->>A: step {index}");
            assistant(
                &format!("m{index}"),
                format!("Block {index}\n\n{}", fence(&body)),
                false,
            )
        })
        .collect();
    show(cx, &app, "thread-selected", entries);
    settle_timeline(cx, window);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let shown = count(cx, window, "Mermaid diagram preview");
    assert!(
        (1..40).contains(&shown),
        "only visible rows mount a page: {shown}"
    );
    let key = |index: usize| {
        diagram_key(
            &format!("m{index}-b1"),
            &format!("sequenceDiagram\n    participant A\n    A->>A: step {index}"),
        )
    };
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            for index in 0..40 {
                chat.diagram_page_message_for_test(&key(index), json!({"height": 150 + index}), cx);
            }
        });
    });
    for item_ix in [0, 39, 12, 0] {
        cx.update(|cx| {
            chat.update(cx, |chat, cx| {
                chat.set_scroll_top_for_test(
                    gpui_kit::ListOffset {
                        item_ix,
                        offset_in_item: px(0.0),
                    },
                    cx,
                );
            });
        });
        settle_timeline(cx, window);
        let shown = count(cx, window, "Mermaid diagram preview");
        assert!(
            (1..40).contains(&shown),
            "at {item_ix}: only visible rows mount a page: {shown}"
        );
        let heights: Vec<f32> = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window
                    .find_all_by_label("Open diagram viewer")
                    .iter()
                    .map(|element| f32::from(element.bounds().size.height))
                    .collect()
            })
            .expect("mounted window");
        assert!(
            heights.iter().all(|height| (150.0..190.0).contains(height)),
            "at {item_ix}: reported heights kept: {heights:?}"
        );
    }
    assert_eq!(
        cx.read(|cx| chat.read(cx).diagram_state_sizes_for_test()).1,
        40
    );
}
