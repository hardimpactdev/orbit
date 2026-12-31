//! The corners of a thread's cards and of the user's own messages are the composer's, and code in
//! a thread is as large as the text around it: read from the painted boxes and the drawn pixels.

#![expect(
    clippy::expect_used,
    reason = "test scenes: a missing window or element fails the test"
)]

use conn_contract::{ChatAttachment, ChatFileAttachment, ChatImageAttachment, lit};
use conn_state::{ItemStatus, ReviewComment, ThreadState, TimelineEntry};
use gpui_kit::test::TestQueryExt as _;
use gpui_kit::{AnyWindowHandle, Bounds, Corners, HeadlessAppContext, Pixels, Window, point, px};

use super::card_shots::{hover, open_thread_scene, open_thread_scene_app, settle};
use super::request_shape_tests::{code_width, has_corners, headless, ink, near};

const WIDTH: f32 = 1100.0;

fn assistant(id: &str, markdown: &str) -> TimelineEntry {
    TimelineEntry::Assistant {
        id: id.to_owned(),
        markdown: markdown.to_owned(),
        streaming: false,
        created_at: None,
        run_id: Some("run-1".to_owned()),
        status: ItemStatus::Completed,
    }
}

fn thread(entries: Vec<TimelineEntry>) -> ThreadState {
    let mut thread = ThreadState::new("thread-selected");
    thread.synchronized = true;
    thread.entries = entries;
    thread
}

/// The bounds of the element whose own id starts with `prefix`.
fn by_id(window: &Window, prefix: &str) -> Bounds<Pixels> {
    window
        .elements()
        .iter()
        .find(|element| {
            element
                .path()
                .last()
                .is_some_and(|id| id.to_string().starts_with(prefix))
        })
        .unwrap_or_else(|| panic!("no element with an id starting `{prefix}`"))
        .bounds()
}

fn code_frame(window: &Window) -> Bounds<Pixels> {
    window
        .elements()
        .iter()
        .find(|element| {
            element
                .label()
                .is_some_and(|label| label.starts_with("Code block"))
        })
        .expect("a code block")
        .bounds()
}

/// The corners of what is painted 3px inside the sides of `frame`, from the top.
fn inside(window: &Window, frame: Bounds<Pixels>) -> Vec<Corners<Pixels>> {
    let scale = window.scale_factor();
    let mut found: Vec<(f32, Corners<Pixels>)> = window
        .painted_quads()
        .into_iter()
        .filter_map(|quad| {
            let at = |v: gpui_kit::ScaledPixels| v.as_f32() / scale;
            let (left, right) = (at(quad.bounds.left()), at(quad.bounds.right()));
            let (top, bottom) = (at(quad.bounds.top()), at(quad.bounds.bottom()));
            let close = |a: f32, b: f32| (a - b).abs() <= 0.5;
            (close(left, f32::from(frame.left()) + 3.0)
                && close(right, f32::from(frame.right()) - 3.0)
                && top > f32::from(frame.top())
                && bottom < f32::from(frame.bottom()))
            .then(|| {
                let corner = |v: gpui_kit::ScaledPixels| px(at(v));
                (
                    top,
                    Corners {
                        top_left: corner(quad.corner_radii.top_left),
                        top_right: corner(quad.corner_radii.top_right),
                        bottom_right: corner(quad.corner_radii.bottom_right),
                        bottom_left: corner(quad.corner_radii.bottom_left),
                    },
                )
            })
        })
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, corners)| corners).collect()
}

#[test]
fn thread_cards_have_the_composers_corners() {
    let mut ctx = headless();
    let mut scene = crate::ui_tests::kitchen_sink_thread();
    scene.entries.retain(|entry| {
        !matches!(
            entry,
            TimelineEntry::UserInputRequest { .. }
                | TimelineEntry::SecretRequest { .. }
                | TimelineEntry::QueuedUser { .. }
        )
    });
    scene.entries.extend(super::card_shots::scene().entries);
    // The run of the last answer changed files.
    scene.entry_timings.insert(
        "answer-2".to_owned(),
        conn_state::EntryTiming {
            run_id: Some("run-1".to_owned()),
            ..conn_state::EntryTiming::default()
        },
    );
    for theme in ["dark-ocean", "conn-light"] {
        let (window, _) = open_thread_scene(&mut ctx, theme, WIDTH, 2400.0, scene.clone());
        ctx.update_window(window, |_, window, _| {
            has_corners(
                window,
                by_id(window, "chat-composer-card"),
                10.0,
                "the composer",
            );
            let mut cards = vec![("a code block", code_frame(window))];
            for id in [
                "agent-msg-agent-1",
                "subagent-sub-1",
                "plan-card-plan-1",
                "changed-files-run-1",
            ] {
                cards.push((id, by_id(window, id)));
            }
            for (card, frame) in cards {
                has_corners(window, frame, 10.0, card);
                let bodies = inside(window, frame);
                assert_eq!(bodies, [Corners::all(px(7.0))], "{theme}: body of {card}");
            }
        })
        .expect("a window");
    }
}

fn user(
    id: &str,
    text: &str,
    attachments: Vec<ChatAttachment>,
    review_comments: Vec<ReviewComment>,
) -> TimelineEntry {
    TimelineEntry::User {
        id: id.to_owned(),
        text: text.to_owned(),
        created_by_agent: false,
        sender: None,
        created_at: None,
        attachments,
        is_steer: false,
        review_comments,
        run_id: None,
    }
}

fn image(id: &str) -> ChatAttachment {
    ChatAttachment::Image(ChatImageAttachment {
        r#type: lit::Image,
        id: id.to_owned(),
        name: format!("{id}.png"),
        mime_type: "image/png".to_owned(),
        size_bytes: 2048,
        source: None,
    })
}

fn file(id: &str) -> ChatAttachment {
    ChatAttachment::File(ChatFileAttachment {
        r#type: lit::File,
        id: id.to_owned(),
        name: format!("{id}.txt"),
        mime_type: "text/plain".to_owned(),
        size_bytes: 2048,
        source: None,
    })
}

#[test]
fn own_messages_have_the_composers_corners_also_in_a_group() {
    let mut ctx = headless();
    let comment = ReviewComment {
        file_path: "src/app.rs".to_owned(),
        range_label: "L12".to_owned(),
        text: "Rename this.".to_owned(),
        diff: "+let total = 1;".to_owned(),
        fence_language: Some("diff".to_owned()),
    };
    let scene = thread(vec![
        user("first", "The first of two.", Vec::new(), Vec::new()),
        user("second", "The second of two.", Vec::new(), Vec::new()),
        user(
            "images",
            "Two pictures.",
            vec![image("a"), image("b")],
            Vec::new(),
        ),
        user("file", "A file.", vec![file("notes")], Vec::new()),
        user("review", "A comment.", Vec::new(), vec![comment]),
    ]);
    let (window, _) = open_thread_scene(&mut ctx, "dark-ocean", WIDTH, 1800.0, scene);
    ctx.update_window(window, |_, window, _| {
        for id in ["first", "second", "images", "file", "review"] {
            let bubble = by_id(window, &format!("chat-user-{id}"));
            has_corners(window, bubble, 10.0, id);
        }
        let file = inside(window, by_id(window, "chat-user-file"));
        assert_eq!(file, [Corners::all(px(7.0))], "the row of a file");

        let review = by_id(window, "review-user-review-0");
        has_corners(window, review, 7.0, "a card in a message");
        assert_eq!(
            inside(window, review),
            [Corners::all(px(4.0))],
            "the code in it"
        );

        // Two pictures side by side: round on the outside, tight where they meet.
        let bubble = by_id(window, "chat-user-images");
        let scale = window.scale_factor();
        let tiles: Vec<_> = window
            .painted_quads()
            .into_iter()
            .filter(|quad| {
                let left = quad.bounds.left().as_f32() / scale;
                let top = quad.bounds.top().as_f32() / scale;
                left > f32::from(bubble.left())
                    && left < f32::from(bubble.right())
                    && top > f32::from(bubble.top())
                    && top < f32::from(bubble.bottom())
            })
            .map(|quad| {
                let at = |v: gpui_kit::ScaledPixels| v.as_f32() / scale;
                [
                    at(quad.corner_radii.top_left),
                    at(quad.corner_radii.top_right),
                    at(quad.corner_radii.bottom_right),
                    at(quad.corner_radii.bottom_left),
                ]
            })
            .collect();
        assert_eq!(tiles, [[7.0, 3.0, 3.0, 7.0], [3.0, 7.0, 7.0, 3.0]]);
    })
    .expect("a window");
}

const ROW: &str = "MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMM";

/// The drawn text in `place` is one of [`ROW`]'s lines at `size_px`.
#[track_caller]
fn drawn_at(
    ctx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    place: Bounds<Pixels>,
    size_px: f32,
) -> Bounds<Pixels> {
    let shot = ctx.capture_screenshot(window).expect("a screenshot");
    let drawn = ink(&shot, WIDTH, place);
    let expected = ctx
        .update_window(window, |_, window, _| code_width(window, ROW, size_px))
        .expect("a window");
    assert!(
        (f32::from(drawn.size.width) - expected).abs() <= 2.0,
        "{}px wide, not {expected}: code of {size_px}px",
        f32::from(drawn.size.width)
    );
    drawn
}

/// A block's code is 13px on 21px lines and starts under the drawn icon of its header.
#[test]
fn a_code_block_is_as_large_as_the_text_and_starts_under_its_icon() {
    let mut ctx = headless();
    for language in ["rust", "ts", "bash"] {
        let markdown = format!("Text.\n\n```{language}\n{ROW}\n{ROW}\n{ROW}\n```");
        let scene = thread(vec![assistant("answer", &markdown)]);
        let (window, _) = open_thread_scene(&mut ctx, "dark-ocean", WIDTH, 800.0, scene);
        hover(&mut ctx, window, point(px(2.0), px(2.0)));
        let (frame, body) = ctx
            .update_window(window, |_, window, _| {
                (code_frame(window), by_id(window, "code-body-"))
            })
            .expect("a window");
        near(
            f32::from(body.size.height),
            63.0 + 2.0 * 12.8,
            "three lines of 21px",
        );
        let code = drawn_at(
            &mut ctx,
            window,
            Bounds::from_corners(
                body.origin + point(px(4.0), px(8.0)),
                point(body.right() - px(8.0), body.bottom() - px(8.0)),
            ),
            13.0,
        );
        let shot = ctx.capture_screenshot(window).expect("a screenshot");
        let icon = ink(
            &shot,
            WIDTH,
            Bounds::from_corners(
                frame.origin + point(px(6.0), px(6.0)),
                frame.origin + point(px(30.0), px(30.0)),
            ),
        );
        near(
            f32::from(code.left()),
            f32::from(icon.left()),
            &format!("{language}: the first glyph under the drawn icon"),
        );
        let start = f32::from(code.left() - frame.left());
        assert!((14.0..=15.5).contains(&start), "{language}: {start}");
    }
}

/// A drawn diff in a message has the same lines.
#[test]
fn a_changed_file_in_a_message_has_the_lines_of_a_block() {
    let mut ctx = headless();
    let markdown = "```diff\n--- a/x.rs\n+++ b/x.rs\n@@ -1,1 +1,3 @@\n same\n+one\n+two\n```";
    let scene = thread(vec![assistant("answer", markdown)]);
    let (window, _) = open_thread_scene(&mut ctx, "dark-ocean", WIDTH, 800.0, scene);
    ctx.update_window(window, |_, window, _| {
        let file = by_id(window, "diff-file-");
        let scale = window.scale_factor();
        let heights: Vec<f32> = window
            .painted_quads()
            .into_iter()
            .filter(|quad| {
                let (left, right) = (quad.bounds.left().as_f32(), quad.bounds.right().as_f32());
                (left / scale - f32::from(file.left())).abs() <= 0.5
                    && (right / scale - f32::from(file.right())).abs() <= 0.5
                    && quad.bounds.top().as_f32() / scale > f32::from(file.top())
            })
            .map(|quad| quad.bounds.size.height.as_f32() / scale)
            .collect();
        assert_eq!(heights, [21.0, 21.0], "the two added lines");
    })
    .expect("a window");
}

/// GPUI clips to rectangles, so the first and the last row of a drawn diff carry the body's round
/// corners themselves: the frame shows in the corners of its body.
#[test]
fn a_drawn_diff_follows_the_corners_of_its_card() {
    let mut ctx = headless();
    for (name, diff, titled) in [
        (
            "one file",
            "--- a/x.rs\n+++ b/x.rs\n@@ -1,1 +1,3 @@\n same\n+one\n+two",
            false,
        ),
        (
            "two files",
            "--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n--- a/y.rs\n+++ b/y.rs\n@@ -1,2 +1,1 @@\n a\n-b",
            true,
        ),
        (
            "no newline",
            "@@ -1 +1 @@\n-a\n+b\n\\ No newline at end of file",
            false,
        ),
    ] {
        let markdown = format!("```diff\n{diff}\n```");
        for theme in ["dark-ocean", "conn-light"] {
            let at = format!("{name}, {theme}");
            let scene = thread(vec![assistant("answer", &markdown)]);
            let (window, _) = open_thread_scene(&mut ctx, theme, WIDTH, 800.0, scene);
            hover(&mut ctx, window, point(px(2.0), px(2.0)));
            let body = ctx
                .update_window(window, |_, window, _| by_id(window, "code-body-"))
                .expect("a window");
            let shot = ctx.capture_screenshot(window).expect("a screenshot");
            let scale = shot.width() as f32 / WIDTH;
            let pixel = |x: f32, y: f32| shot.get_pixel((x * scale) as u32, (y * scale) as u32).0;
            let (left, right) = (f32::from(body.left()), f32::from(body.right()));
            let (top, bottom) = (f32::from(body.top()), f32::from(body.bottom()));
            // The frame's own fill, in the 3px beside the body.
            let frame = pixel(left - 1.5, f32::from(body.center().y));
            for (corner, x, y, inward) in [
                ("top left", left, top, (1.0, 1.0)),
                ("top right", right, top, (-1.0, 1.0)),
                ("bottom left", left, bottom, (1.0, -1.0)),
                ("bottom right", right, bottom, (-1.0, -1.0)),
            ] {
                let at_px = |by: f32| pixel(x + inward.0 * by, y + inward.1 * by);
                // A 7px curve is 2.05px in on the diagonal.
                for outside in [0.25, 0.75, 1.25] {
                    assert_eq!(at_px(outside), frame, "{at}: {corner}, {outside}px in");
                }
                assert_ne!(at_px(3.25), frame, "{at}: {corner}, inside the curve");
                // The row's fill reaches the side again past the curve.
                if !(titled && inward.1 > 0.0) {
                    assert_ne!(
                        pixel(x + inward.0 * 0.75, y + inward.1 * 8.5),
                        frame,
                        "{at}: {corner}, the straight side"
                    );
                }
            }
        }
    }
}

/// What a tool printed is 12px code on 18px lines.
#[test]
fn a_tools_output_is_12px() {
    let mut ctx = headless();
    let scene = thread(vec![
        TimelineEntry::BackgroundCommand {
            id: "bg-1".to_owned(),
            summary: "Command \"cargo test\" finished".to_owned(),
            label: Some("cargo test".to_owned()),
            outcome: conn_state::BackgroundCommandOutcome::Finished,
            exit_code: Some(0),
            detail: Some(format!("{ROW}\n{ROW}")),
        },
        assistant("answer", "Done."),
    ]);
    let (window, _, app) =
        open_thread_scene_app(&mut ctx, "dark-ocean", WIDTH, 800.0, scene, |_| {});
    ctx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.toggle_expanded("bg-1", cx));
    });
    settle(&mut ctx, window);
    let panel = ctx
        .update_window(window, |_, window, _| by_id(window, "bgcmd-detail-bg-1"))
        .expect("a window");
    let lines = (f32::from(panel.size.height) - 16.0 - 2.0) / 18.0;
    near(lines.fract(), 0.0, "whole lines of 18px");
    assert!(lines >= 2.0, "{lines} lines");
    // The last two are the output.
    drawn_at(
        &mut ctx,
        window,
        Bounds::from_corners(
            point(panel.left() + px(4.0), panel.bottom() - px(9.0 + 36.0)),
            point(panel.right() - px(6.0), panel.bottom() - px(4.0)),
        ),
        12.0,
    );
}

/// Renders a thread's cards, own messages and code offscreen to PNG, in dark and light.
///
/// `CONN_CARD_SHAPE_SHOTS_DIR=<dir> cargo test -p conn-app render_card_shape_screenshots -- --ignored`
#[test]
#[ignore = "writes PNGs; set CONN_CARD_SHAPE_SHOTS_DIR"]
fn render_card_shape_screenshots() {
    let Some(dir) = std::env::var_os("CONN_CARD_SHAPE_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let mut ctx = headless();
    let mut scene = thread(vec![
        user("first", "The first of two.", Vec::new(), Vec::new()),
        user(
            "second",
            "The second of two, with a file.",
            vec![image("a"), image("b"), file("notes")],
            Vec::new(),
        ),
        user(
            "review",
            "A comment.",
            Vec::new(),
            vec![ReviewComment {
                file_path: "src/app.rs".to_owned(),
                range_label: "L12".to_owned(),
                text: "Rename this.".to_owned(),
                diff: "-let sum = 1;\n+let total = 1;".to_owned(),
                fence_language: Some("diff".to_owned()),
            }],
        ),
        assistant(
            "answer",
            "Run `cargo test --locked` first. The chip of `a_name_that_is_long_enough_to_be_\
             wider_than_one_whole_line_of_the_messages_column_so_that_it_breaks_over_two_lines_\
             of_the_paragraph` breaks, and the text goes on.\n\n```rust\nfn main() {\n    \
             println!(\"hello\");\n}\n```\n\n```diff\n--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n \
             same\n-one\n+two\n```",
        ),
    ]);
    scene.working = false;
    for (theme, label) in [("dark-ocean", "dark"), ("conn-light", "light")] {
        let (window, _) = open_thread_scene(&mut ctx, theme, WIDTH, 1300.0, scene.clone());
        ctx.capture_screenshot(window)
            .expect("a screenshot")
            .save(dir.join(format!("cards-{label}.png")))
            .expect("a saved PNG");
    }
}
