//! The gap between the last timeline row and the composer card.

use conn_state::{EntryTiming, ItemStatus, ThreadState, TimelineEntry};
use conn_theme::Tokens;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, HeadlessAppContext, Point, WindowBounds,
    WindowOptions, px, size,
};

use super::card_shots::{hover, settle};
use crate::app::{ConnMacApp, register_keybindings};

const WIDTH_PX: f32 = 1100.0;
const HEIGHT_PX: f32 = 720.0;

fn user(id: &str, text: &str, run: &str) -> TimelineEntry {
    TimelineEntry::User {
        id: id.to_owned(),
        text: text.to_owned(),
        created_by_agent: false,
        sender: None,
        created_at: None,
        attachments: Vec::new(),
        is_steer: false,
        review_comments: Vec::new(),
        run_id: Some(run.to_owned()),
    }
}

fn assistant(id: &str, text: &str, run: &str) -> TimelineEntry {
    TimelineEntry::Assistant {
        id: id.to_owned(),
        markdown: text.to_owned(),
        streaming: false,
        created_at: None,
        run_id: Some(run.to_owned()),
        status: ItemStatus::Completed,
    }
}

fn tool(id: &str, title: &str, status: ItemStatus) -> TimelineEntry {
    TimelineEntry::Tool {
        id: id.to_owned(),
        kind: "command".to_owned(),
        title: title.to_owned(),
        detail: None,
        status,
        output_omitted: false,
    }
}

fn timing(thread: &mut ThreadState, id: &str, start: i64, done: bool) {
    thread.entry_timings.insert(
        id.to_owned(),
        EntryTiming {
            run_id: Some("run-1".to_owned()),
            started_at_ms: Some(start),
            completed_at_ms: done.then_some(start + 3_000),
        },
    );
}

const LONG: &str = "Fix A, the rendering fix, is ready as a PR. I have sent it to the PR manager and merged it into your dev app. The merge had no conflicts, and it is rebuilding now.\n\nWith a working thread open, the app now draws 30 frames a second instead of 120.";

/// Earlier turns, enough to fill the window so the timeline scrolls.
fn history() -> Vec<TimelineEntry> {
    (0..6)
        .flat_map(|n| {
            [
                user(
                    &format!("hu-{n}"),
                    "An earlier question.",
                    &format!("h-{n}"),
                ),
                assistant(&format!("ha-{n}"), LONG, &format!("h-{n}")),
            ]
        })
        .collect()
}

/// A finished turn: a message, some work, then the final paragraph.
fn idle_thread() -> ThreadState {
    let mut thread = ThreadState::new("thread-selected");
    thread.synchronized = true;
    thread.entries = history();
    thread.entries.extend([
        user("u-1", "Run the tests and tell me what happened.", "run-1"),
        tool("tool-1", "cargo test -p conn-app", ItemStatus::Completed),
        assistant("answer-1", LONG, "run-1"),
    ]);
    timing(&mut thread, "tool-1", 0, true);
    thread
}

/// A live turn that has only started thinking: the "Working" row and "Thinking" show last.
fn running_thread() -> ThreadState {
    let mut thread = ThreadState::new("thread-selected");
    thread.synchronized = true;
    thread.working = true;
    thread.entries = history();
    thread.entries.extend([
        user("u-1", "Run the tests and tell me what happened.", "run-1"),
        assistant("answer-1", LONG, "run-1"),
        user("u-2", "Now check the idle gap too.", "run-2"),
    ]);
    thread
}

/// A hidden offscreen window showing `thread`, with the app so a test can change the thread later.
fn open(
    ctx: &mut HeadlessAppContext,
    theme_id: &str,
    thread: ThreadState,
) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    let theme = conn_theme::theme_by_id(theme_id)
        .unwrap_or_else(|| panic!("{theme_id} is not a built-in theme"));
    let tokens = Tokens::derive(&theme);
    let (window, app) = ctx.update(|cx| {
        gpui_kit::init(cx);
        crate::fonts::register(cx);
        crate::theme::apply_kit_theme(&tokens, cx);
        register_keybindings(cx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(WIDTH_PX), px(HEIGHT_PX)),
                ))),
                focus: false,
                show: false,
                ..Default::default()
            },
            cx,
            {
                let tokens = tokens.clone();
                move |window, cx| cx.new(|cx| ConnMacApp::new(theme.id, tokens, None, window, cx))
            },
        )
        .unwrap_or_else(|error| panic!("no window: {error}"))
    });
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(crate::ui_tests::kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        });
    });
    settle(ctx, window);
    (window, app)
}

fn set_thread_no_paint(
    ctx: &mut HeadlessAppContext,
    app: &Entity<ConnMacApp>,
    mut thread: ThreadState,
) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_REV: AtomicU64 = AtomicU64::new(100);
    thread.revision = NEXT_REV.fetch_add(1, Ordering::Relaxed);
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        });
    });
}

fn set_thread(
    ctx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    thread: ThreadState,
) {
    set_thread_no_paint(ctx, app, thread);
    settle(ctx, window);
}

/// The bounds of the element with the id `id`.
fn bounds_by_id(
    ctx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    id: &str,
) -> Bounds<gpui_kit::Pixels> {
    ctx.update_window(window, |_, w, _| {
        w.elements()
            .iter()
            .find(|e| e.path().last().is_some_and(|last| last.to_string() == id))
            .unwrap_or_else(|| panic!("no element with the id `{id}`"))
            .bounds()
    })
    .unwrap_or_else(|error| panic!("no window: {error}"))
}

/// Distance from the bottom of the element `content` to the top of the composer card.
fn gap_below(ctx: &mut HeadlessAppContext, window: AnyWindowHandle, content: &str) -> f32 {
    let content = bounds_by_id(ctx, window, content);
    let card = bounds_by_id(ctx, window, "chat-composer-card");
    f32::from(card.top()) - f32::from(content.bottom())
}

/// The middle of the element `id`, where a pointer hovers it.
fn center_of(
    ctx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    id: &str,
) -> Point<gpui_kit::Pixels> {
    bounds_by_id(ctx, window, id).center()
}

/// Scrolls the timeline by `dy` pixels, as a trackpad does; a negative `dy` scrolls toward the end.
fn scroll_timeline(ctx: &mut HeadlessAppContext, window: AnyWindowHandle, dy: f32) {
    let at = Point::new(px(WIDTH_PX / 2.0 + 120.0), px(HEIGHT_PX / 3.0));
    ctx.update_window(window, |_, w, c| {
        w.render_frame(c);
        w.dispatch_event(
            gpui_kit::InputEvent::to_platform_input(gpui_kit::ScrollEvent {
                position: at,
                delta: gpui_kit::ScrollDelta::Pixels(Point::new(px(0.0), px(dy))),
                modifiers: w.modifiers(),
                touch_phase: gpui_kit::TouchPhase::Moved,
                ..Default::default()
            }),
            c,
        );
    })
    .unwrap_or_else(|error| panic!("no scroll: {error}"));
    settle(ctx, window);
}

fn headless() -> HeadlessAppContext {
    HeadlessAppContext::with_platform(
        std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
        std::sync::Arc::new(crate::superhero::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    )
}

fn assert_gap(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() <= 1.0,
        "{what}: {actual}px is not the running gap, {expected}px"
    );
}

/// The running thread's gap, from the "Thinking" row to the composer. Nick likes it: it is the
/// one gap for every state.
fn running_gap(ctx: &mut HeadlessAppContext, theme: &str) -> f32 {
    let (window, _app) = open(ctx, theme, running_thread());
    let gap = gap_below(ctx, window, "timeline-thinking");
    assert_gap(gap, 28.0, "running gap in the window");
    gap
}

/// A thread whose last row is the final paragraph sits as far above the composer as the
/// "Thinking" row does, in dark and light.
#[test]
fn idle_message_gap_matches_the_running_gap() {
    let mut ctx = headless();
    for theme in ["dark-ocean", "conn-light"] {
        let running = running_gap(&mut ctx, theme);
        let (window, _app) = open(&mut ctx, theme, idle_thread());
        let idle = gap_below(&mut ctx, window, "assistant-actions-answer-1");
        assert_gap(idle, running, &format!("{theme}: idle message actions"));
    }
}

/// The turn ends while the window shows it: `LiveTail` stays hidden while prose streams at the
/// tail, `show_meta`'s `28px` slot is reserved during `working = true` (0px shift on `TurnComplete`),
/// and starting a new turn places `"Thinking"` cleanly at the `28px` end gap.
#[test]
fn gap_holds_when_a_running_turn_ends() {
    let mut ctx = headless();
    let mut live = idle_thread();
    live.working = true;
    let (window, app) = open(&mut ctx, "dark-ocean", live);
    assert!(
        !has_element(&mut ctx, window, "timeline-thinking"),
        "LiveTail must not appear below a streaming/trailing Assistant row"
    );
    let reserved_meta = bounds_by_id(&mut ctx, window, "assistant-meta-reserve-answer-1");
    assert_gap(
        f32::from(reserved_meta.size.height),
        28.0,
        "reserved assistant meta height",
    );
    let live_answer_top =
        f32::from(bounds_by_id(&mut ctx, window, "assistant-text-answer-1").top());
    let live_gap = gap_below(&mut ctx, window, "assistant-meta-reserve-answer-1");
    assert_gap(live_gap, 28.0, "live reserved-meta gap");

    set_thread(&mut ctx, window, &app, idle_thread());
    let done_answer_top =
        f32::from(bounds_by_id(&mut ctx, window, "assistant-text-answer-1").top());
    assert!(
        (done_answer_top - live_answer_top).abs() <= 0.5,
        "TurnComplete must produce 0px shift (live={live_answer_top}, done={done_answer_top})"
    );
    let idle = gap_below(&mut ctx, window, "assistant-actions-answer-1");
    assert_gap(idle, 28.0, "gap after the turn ends");

    // Starting a fresh turn on the open thread puts `Thinking` right at the 28px end gap.
    let mut next = idle_thread();
    next.working = true;
    next.entries.push(user("u-2", "Go again.", "run-2"));
    set_thread(&mut ctx, window, &app, next);
    assert!(
        has_element(&mut ctx, window, "timeline-thinking"),
        "LiveTail shows before prose starts streaming"
    );
    let gap = gap_below(&mut ctx, window, "timeline-thinking");
    assert_gap(gap, 28.0, "new turn Thinking row sits at 28px end gap");
}

fn draw_one_frame(ctx: &mut HeadlessAppContext, window: AnyWindowHandle) {
    ctx.update_window(window, |_, w, c| w.render_frame(c))
        .unwrap_or_else(|error| panic!("no frame: {error}"));
    ctx.run_until_parked();
}

fn has_element(ctx: &mut HeadlessAppContext, window: AnyWindowHandle, id: &str) -> bool {
    ctx.update_window(window, |_, w, _| {
        w.elements()
            .iter()
            .any(|e| e.path().last().is_some_and(|last| last.to_string() == id))
    })
    .unwrap_or(false)
}

fn thinking(id: &str, text: &str, streaming: bool) -> TimelineEntry {
    TimelineEntry::Thinking {
        id: id.to_owned(),
        text: text.to_owned(),
        streaming,
    }
}

/// First-principles live-turn lifecycle:
/// - Last visible row always sits at `28px` above the composer (never a lingering blank void).
/// - Live compact work block grows once from 1 row to 2 rows when thought text arrives, stays
///   fixed-height even for very long unpunctuated thoughts, and hands off to `"Worked for"` +
///   1-line reply within `~1.25px` (calm transition without any frame-to-frame height reserve).
/// - `TurnComplete` produces exact `0px` shift, and inter-turn spacing is always exact.
#[test]
fn live_turn_is_calm_and_ends_at_the_end_gap() {
    let mut ctx = headless();
    let (window, app) = open(&mut ctx, "dark-ocean", idle_thread());

    // 1. Send new turn (`u-2`): 1-row `LiveTail` sits cleanly at 28px above composer.
    let mut t = idle_thread();
    t.working = true;
    t.entries.push(user("u-2", "Short question.", "run-2"));
    set_thread(&mut ctx, window, &app, t.clone());
    assert_gap(
        gap_below(&mut ctx, window, "timeline-thinking"),
        28.0,
        "initial Working + Thinking sits at 28px",
    );

    // 2. First thought text grows `LiveTail` once from 1 row to 2 rows, still at 28px.
    t.entries
        .push(thinking("th-2", "Checking the spacing math.", true));
    timing(&mut t, "th-2", 0, false);
    set_thread(&mut ctx, window, &app, t.clone());
    let u2_bottom_2row = f32::from(bounds_by_id(&mut ctx, window, "user-actions-u-2").bottom());
    assert_gap(
        gap_below(&mut ctx, window, "live-status-th-2"),
        28.0,
        "2-row live work sits at 28px",
    );

    // 3. Long unpunctuated thought preview stays bounded to 1 line (0px shift!).
    *t.entries.last_mut().unwrap() = thinking(
        "th-2",
        "Checking the spacing math across the entire virtualized timeline with an intentionally long unpunctuated reasoning stream that previously wrapped across many lines and inflated a runaway high water mark",
        true,
    );
    set_thread(&mut ctx, window, &app, t.clone());
    let u2_bottom_long_think =
        f32::from(bounds_by_id(&mut ctx, window, "user-actions-u-2").bottom());
    assert!(
        (u2_bottom_long_think - u2_bottom_2row).abs() <= 0.5,
        "long thought preview must stay single-line with 0px shift ({u2_bottom_2row} -> {u2_bottom_long_think})"
    );
    assert_gap(
        gap_below(&mut ctx, window, "live-status-th-2"),
        28.0,
        "long thought preview keeps 28px end gap",
    );

    // 4. Short 1-line streaming reply replaces 2-row `LiveTail` (`85.25px` -> `84.0px`: <= 2px!).
    *t.entries.last_mut().unwrap() = thinking("th-2", "Done thinking.", false);
    timing(&mut t, "th-2", 0, true);
    t.entries.push(TimelineEntry::Assistant {
        id: "a-2".into(),
        markdown: "All green.".into(),
        streaming: true,
        created_at: None,
        run_id: Some("run-2".into()),
        status: ItemStatus::Running,
    });
    set_thread(&mut ctx, window, &app, t.clone());
    let u2_bottom_1l_reply = f32::from(bounds_by_id(&mut ctx, window, "user-actions-u-2").bottom());
    let a2_top_streaming = f32::from(bounds_by_id(&mut ctx, window, "assistant-text-a-2").top());
    assert!(
        (u2_bottom_1l_reply - u2_bottom_2row).abs() <= 2.5,
        "2-row live work -> Worked + 1-line reply handoff must be calm ({u2_bottom_2row} -> {u2_bottom_1l_reply})"
    );
    assert_gap(
        gap_below(&mut ctx, window, "assistant-meta-reserve-a-2"),
        28.0,
        "streaming reply sits at 28px",
    );

    // 5. TurnComplete: exact 0px vertical shift on both user bubble and reply, exact 28px gap.
    t.working = false;
    *t.entries.last_mut().unwrap() = assistant("a-2", "All green.", "run-2");
    set_thread(&mut ctx, window, &app, t.clone());
    let u2_bottom_done = f32::from(bounds_by_id(&mut ctx, window, "user-actions-u-2").bottom());
    let a2_top_done = f32::from(bounds_by_id(&mut ctx, window, "assistant-text-a-2").top());
    assert!(
        (u2_bottom_done - u2_bottom_1l_reply).abs() <= 0.5,
        "TurnComplete must not shift user bubble ({u2_bottom_1l_reply} -> {u2_bottom_done})"
    );
    assert!(
        (a2_top_done - a2_top_streaming).abs() <= 0.5,
        "TurnComplete must not shift assistant reply ({a2_top_streaming} -> {a2_top_done})"
    );
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-a-2"),
        28.0,
        "settled short turn sits cleanly at 28px (no leftover blank runway)",
    );

    // 6. Next turn preserves exact 41.5px inter-turn history layout gap and collapses cleanly to 28px.
    let mut third = t.clone();
    third.working = true;
    third
        .entries
        .push(user("u-3", "Run several checks.", "run-3"));
    third.entries.push(assistant("a-3-interim", LONG, "run-3"));
    third
        .entries
        .push(tool("turn3-1", "scripts/check.sh", ItemStatus::Running));
    timing(&mut third, "turn3-1", 0, false);
    set_thread(&mut ctx, window, &app, third.clone());
    let a2_actions_bottom =
        f32::from(bounds_by_id(&mut ctx, window, "assistant-actions-a-2").bottom());
    let u3_top = f32::from(bounds_by_id(&mut ctx, window, "chat-user-u-3").top());
    assert_gap(
        u3_top - a2_actions_bottom,
        41.5,
        "finished turn keeps exact 41.5px history spacing on next send",
    );
    assert_gap(
        gap_below(&mut ctx, window, "live-tool-turn3-1"),
        28.0,
        "multi-step live tool sits at 28px",
    );

    // Tool-only turn finishes: folds cleanly to `Worked for` at 28px with zero residual blank space.
    third.working = false;
    *third.entries.last_mut().unwrap() = tool("turn3-1", "scripts/check.sh", ItemStatus::Completed);
    timing(&mut third, "turn3-1", 0, true);
    set_thread(&mut ctx, window, &app, third.clone());
    assert_gap(
        gap_below(&mut ctx, window, "work-header-work-group-turn3-1"),
        28.0,
        "collapsed tool-only turn sits cleanly at 28px (no empty void)",
    );

    // Long reply (`streaming -> done`): 0px vertical shift on TurnComplete and exact 28px gap.
    let mut t4 = third.clone();
    t4.working = true;
    t4.entries
        .push(user("u-4", "Give a detailed summary.", "run-4"));
    t4.entries.push(TimelineEntry::Assistant {
        id: "a-4".into(),
        markdown: format!("{LONG}\n\n{LONG}"),
        streaming: true,
        created_at: None,
        run_id: Some("run-4".into()),
        status: ItemStatus::Running,
    });
    set_thread(&mut ctx, window, &app, t4.clone());
    let a4_top_streaming = f32::from(bounds_by_id(&mut ctx, window, "assistant-text-a-4").top());
    assert_gap(
        gap_below(&mut ctx, window, "assistant-meta-reserve-a-4"),
        28.0,
        "long streaming reply sits at 28px",
    );
    t4.working = false;
    *t4.entries.last_mut().unwrap() = assistant("a-4", &format!("{LONG}\n\n{LONG}"), "run-4");
    set_thread(&mut ctx, window, &app, t4);
    let a4_top_done = f32::from(bounds_by_id(&mut ctx, window, "assistant-text-a-4").top());
    assert!(
        (a4_top_done - a4_top_streaming).abs() <= 0.5,
        "long reply TurnComplete must have 0px shift ({a4_top_streaming} -> {a4_top_done})"
    );
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-a-4"),
        28.0,
        "finished long reply sits at 28px",
    );

    // 7. Switching to another idle thread stays cleanly at 28px.
    let mut other = idle_thread();
    other.thread_id = "thread-other".to_owned();
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test("thread-other".to_owned(), other, cx);
            app.select_thread("thread-other".to_owned(), cx);
        });
    });
    settle(&mut ctx, window);
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-answer-1"),
        28.0,
        "other thread sits cleanly at 28px",
    );
}

/// Negative cases: scrolled-up user is never yanked to bottom; manually expanding/collapsing a
/// work group returns to exact 28px gap; short non-overflowing threads stay top-aligned.
#[test]
fn per_turn_tail_reserve_negative_cases() {
    let mut ctx = headless();

    // 1. Scrolled-up user is not yanked back to the bottom while a turn streams or finishes.
    let (window, app) = open(&mut ctx, "dark-ocean", idle_thread());
    let mut t = idle_thread();
    t.working = true;
    t.entries.push(user("u-2", "Start work.", "run-2"));
    set_thread(&mut ctx, window, &app, t.clone());
    scroll_timeline(&mut ctx, window, 450.0);
    let scrolled_top_before =
        ctx.update(|cx| app.read(cx).chat_for_test().read(cx).scroll_top_for_test());
    assert!(
        scrolled_top_before.item_ix < 10,
        "expected timeline to be scrolled up away from tail"
    );
    t.working = false;
    t.entries.push(assistant("a-2", "Done.", "run-2"));
    set_thread(&mut ctx, window, &app, t);
    let scrolled_top_after =
        ctx.update(|cx| app.read(cx).chat_for_test().read(cx).scroll_top_for_test());
    assert_eq!(
        scrolled_top_after.item_ix, scrolled_top_before.item_ix,
        "TurnComplete must not yank a scrolled-up user back to the bottom"
    );

    // 2. Manually expanding & collapsing a WorkGroup always returns to exact 28px gap.
    let (window, app) = open(&mut ctx, "dark-ocean", idle_thread());
    let mut t = idle_thread();
    t.working = true;
    t.entries.push(user("u-2", "Inspect.", "run-2"));
    t.entries.extend([
        tool("t2-1", "rg foo", ItemStatus::Completed),
        tool("t2-2", "rg bar", ItemStatus::Completed),
        tool("t2-3", "rg baz", ItemStatus::Completed),
    ]);
    for id in ["t2-1", "t2-2", "t2-3"] {
        timing(&mut t, id, 0, true);
    }
    t.working = false;
    t.entries.push(assistant("a-2", "Checked.", "run-2"));
    set_thread(&mut ctx, window, &app, t);
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-a-2"),
        28.0,
        "settled short turn sits at 28px before manual expand",
    );
    ctx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.toggle_expanded("work-group-t2-1", cx));
    });
    settle(&mut ctx, window);
    ctx.update(|cx| {
        let chat = app.read(cx).chat_for_test();
        chat.update(cx, |chat, cx| chat.toggle_expanded("work-group-t2-1", cx));
    });
    settle(&mut ctx, window);
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-a-2"),
        28.0,
        "expanding and collapsing a WorkGroup keeps exact 28px gap",
    );

    // 3. Short non-overflowing thread stays top-aligned.
    let mut short = ThreadState::new("thread-selected");
    short.synchronized = true;
    short.entries = vec![user("u-short-1", "Hi!", "run-s1")];
    let (window, app) = open(&mut ctx, "dark-ocean", short.clone());
    let top_before = f32::from(bounds_by_id(&mut ctx, window, "chat-user-u-short-1").top());
    short.working = true;
    short
        .entries
        .push(user("u-short-2", "Still short.", "run-s2"));
    set_thread(&mut ctx, window, &app, short);
    let top_after = f32::from(bounds_by_id(&mut ctx, window, "chat-user-u-short-1").top());
    assert!(
        (top_after - top_before).abs() <= 0.5,
        "short non-overflowing thread must stay top-aligned ({top_before} -> {top_after})"
    );
}

/// Whatever the last row is, the gap is the same.
#[test]
fn every_last_row_sits_at_the_running_gap() {
    let mut ctx = headless();
    let running = running_gap(&mut ctx, "dark-ocean");

    // A user message is last.
    let mut thread = ThreadState::new("thread-selected");
    thread.synchronized = true;
    thread.entries = history();
    thread
        .entries
        .push(user("u-9", "Is anyone there?", "run-9"));
    let (window, _app) = open(&mut ctx, "dark-ocean", thread);
    let gap = gap_below(&mut ctx, window, "user-actions-u-9");
    assert_gap(gap, running, "last user message");

    // A settled "Worked for" fold is last.
    let mut thread = ThreadState::new("thread-selected");
    thread.synchronized = true;
    thread.entries = history();
    thread.entries.extend([
        user("u-1", "Run it.", "run-1"),
        tool("tool-1", "cargo test -p conn-app", ItemStatus::Completed),
    ]);
    timing(&mut thread, "tool-1", 0, true);
    let (window, _app) = open(&mut ctx, "dark-ocean", thread);
    let gap = gap_below(&mut ctx, window, "work-header-work-group-tool-1");
    assert_gap(gap, running, "last work fold");
}

/// Renders the running and idle states offscreen to PNG in dark.
///
/// `CONN_BOTTOM_GAP_SHOTS_DIR=<dir> CONN_BOTTOM_GAP_SHOTS_PREFIX=after cargo test -p conn-app
/// render_bottom_gap_screenshots -- --ignored`
#[test]
#[ignore = "writes PNGs; set CONN_BOTTOM_GAP_SHOTS_DIR"]
fn render_bottom_gap_screenshots() {
    let Some(dir) = std::env::var_os("CONN_BOTTOM_GAP_SHOTS_DIR") else {
        return;
    };
    let prefix =
        std::env::var("CONN_BOTTOM_GAP_SHOTS_PREFIX").unwrap_or_else(|_| "shot".to_owned());
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap_or_else(|error| panic!("no output folder: {error}"));
    let mut ctx = headless();
    for (state, thread) in [("running", running_thread()), ("idle", idle_thread())] {
        let (window, _app) = open(&mut ctx, "dark-ocean", thread);
        let content = if state == "running" {
            "timeline-thinking"
        } else {
            // Hover the last message, as Nick's pointer does, so its actions row shows.
            let at = center_of(&mut ctx, window, "assistant-body-answer-1");
            hover(&mut ctx, window, at);
            "assistant-actions-answer-1"
        };
        eprintln!(
            "{prefix} {state}: gap {}px",
            gap_below(&mut ctx, window, content)
        );
        let image = ctx
            .capture_screenshot(window)
            .unwrap_or_else(|error| panic!("no screenshot: {error}"));
        image
            .save(dir.join(format!("{prefix}-{state}-dark.png")))
            .unwrap_or_else(|error| panic!("no PNG saved: {error}"));
    }
}

/// Captures dark & light verification PNGs for chat turn zero-shift (`streaming` vs `done`) and
/// all 4 inner-shell layout combinations (`default`, `panel`, `collapsed`, `maximized`).
///
/// `CONN_UI_POLISH_SHOTS_DIR=<dir> cargo test --locked -p conn-app --bin conn-app render_ui_polish_screenshots -- --ignored`
#[test]
#[ignore = "writes PNGs; set CONN_UI_POLISH_SHOTS_DIR"]
fn render_ui_polish_screenshots() {
    let Some(dir) = std::env::var_os("CONN_UI_POLISH_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap_or_else(|error| panic!("no output folder: {error}"));
    let mut ctx = headless();
    for (theme_id, theme_label) in [("dark-ocean", "dark"), ("conn-light", "light")] {
        let (window, app) = open(&mut ctx, theme_id, idle_thread());
        // 1. Streaming short reply on newly sent turn (reserved 180px tail + hidden Working).
        let mut t = idle_thread();
        t.working = true;
        t.entries
            .push(user("u-2", "Verify zero layout shift.", "run-2"));
        set_thread(&mut ctx, window, &app, t.clone());
        t.entries
            .push(thinking("th-2", "Checking timeline tail.", false));
        timing(&mut t, "th-2", 0, true);
        t.entries.push(TimelineEntry::Assistant {
            id: "a-2".into(),
            markdown: "Zero layout shift confirmed.".into(),
            streaming: true,
            created_at: None,
            run_id: Some("run-2".into()),
            status: ItemStatus::Running,
        });
        set_thread(&mut ctx, window, &app, t.clone());
        let stream_u2 = f32::from(bounds_by_id(&mut ctx, window, "user-actions-u-2").bottom());
        let stream_a2 = f32::from(bounds_by_id(&mut ctx, window, "assistant-text-a-2").top());
        ctx.capture_screenshot(window)
            .unwrap_or_else(|e| panic!("screenshot: {e}"))
            .save(dir.join(format!("turn-streaming-{theme_label}.png")))
            .unwrap_or_else(|e| panic!("save png: {e}"));

        // 2. TurnComplete (exact 0px shift).
        t.working = false;
        *t.entries.last_mut().unwrap() = assistant("a-2", "Zero layout shift confirmed.", "run-2");
        set_thread(&mut ctx, window, &app, t);
        let done_u2 = f32::from(bounds_by_id(&mut ctx, window, "user-actions-u-2").bottom());
        let done_a2 = f32::from(bounds_by_id(&mut ctx, window, "assistant-text-a-2").top());
        eprintln!(
            "ui-polish {theme_label}: u2_bottom {stream_u2:.2} -> {done_u2:.2} (delta {:.2}px), a2_top {stream_a2:.2} -> {done_a2:.2} (delta {:.2}px)",
            done_u2 - stream_u2,
            done_a2 - stream_a2
        );
        ctx.capture_screenshot(window)
            .unwrap_or_else(|e| panic!("screenshot: {e}"))
            .save(dir.join(format!("turn-done-{theme_label}.png")))
            .unwrap_or_else(|e| panic!("save png: {e}"));

        // 3. Inner shell layouts: right panel open, collapsed sidebar, maximized panel.
        ctx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
        settle(&mut ctx, window);
        ctx.capture_screenshot(window)
            .unwrap_or_else(|e| panic!("screenshot: {e}"))
            .save(dir.join(format!("shell-panel-{theme_label}.png")))
            .unwrap_or_else(|e| panic!("save png: {e}"));

        ctx.update(|cx| app.update(cx, |app, cx| app.toggle_sidebar(cx)));
        settle(&mut ctx, window);
        ctx.capture_screenshot(window)
            .unwrap_or_else(|e| panic!("screenshot: {e}"))
            .save(dir.join(format!("shell-collapsed-panel-{theme_label}.png")))
            .unwrap_or_else(|e| panic!("save png: {e}"));

        ctx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel_maximized(cx)));
        settle(&mut ctx, window);
        ctx.capture_screenshot(window)
            .unwrap_or_else(|e| panic!("screenshot: {e}"))
            .save(dir.join(format!("shell-maximized-{theme_label}.png")))
            .unwrap_or_else(|e| panic!("save png: {e}"));
    }
}

/// The last message's actions row (copy, fork, time) is content: hovered or not, it ends the
/// running gap above the composer, and it never overlaps the message or the composer.
#[test]
fn last_message_actions_row_sits_at_the_running_gap() {
    let mut ctx = headless();
    let running = running_gap(&mut ctx, "dark-ocean");
    let (window, _app) = open(&mut ctx, "dark-ocean", idle_thread());
    let before = gap_below(&mut ctx, window, "assistant-actions-answer-1");
    assert_gap(before, running, "actions row, not hovered");

    let at = center_of(&mut ctx, window, "assistant-body-answer-1");
    hover(&mut ctx, window, at);
    let body = bounds_by_id(&mut ctx, window, "assistant-body-answer-1");
    let actions = bounds_by_id(&mut ctx, window, "assistant-actions-answer-1");
    let card = bounds_by_id(&mut ctx, window, "chat-composer-card");
    assert!(
        actions.top() >= body.bottom(),
        "the actions row overlaps the message: {actions:?} vs {body:?}"
    );
    assert!(
        actions.bottom() < card.top(),
        "the actions row reaches the composer: {actions:?} vs {card:?}"
    );
    let hovered = gap_below(&mut ctx, window, "assistant-actions-answer-1");
    assert_gap(hovered, running, "actions row, hovered");
    assert!(
        (hovered - before).abs() <= 0.5,
        "hovering moved the row: {before}px, then {hovered}px"
    );
}

/// Scrolled away and back to the end, the whole last row shows, actions row included.
#[test]
fn scrolled_to_the_end_shows_the_whole_last_row() {
    let mut ctx = headless();
    let running = running_gap(&mut ctx, "dark-ocean");
    let (window, _app) = open(&mut ctx, "dark-ocean", idle_thread());
    scroll_timeline(&mut ctx, window, 200.0);
    let away = gap_below(&mut ctx, window, "assistant-actions-answer-1");
    assert!(
        away < -100.0,
        "the timeline did not scroll up: gap {away}px"
    );
    for _ in 0..4 {
        scroll_timeline(&mut ctx, window, -2_000.0);
    }
    let gap = gap_below(&mut ctx, window, "assistant-actions-answer-1");
    assert_gap(gap, running, "actions row at the scroll end");
}

/// Replace both ends of a measured list, then leave and return. The same text should sit at
/// the same pixel even though its virtual list index changed twice.
#[test]
fn history_splices_and_thread_switch_keep_the_visible_line() {
    fn page(start: usize) -> ThreadState {
        let mut thread = ThreadState::new("thread-selected");
        thread.synchronized = true;
        thread.has_more_history = true;
        thread.has_newer_history = true;
        thread.entries = (start..start + 48)
            .map(|n| assistant(&format!("row-{n}"), LONG, &format!("run-{n}")))
            .collect();
        thread
    }
    let mut ctx = headless();
    let mut first = page(32);
    first.has_newer_history = false;
    let (window, app) = open(&mut ctx, "dark-ocean", first);
    let chat = ctx.update(|cx| app.read(cx).chat_for_test());
    let saved = super::ReadingPosition {
        item: "row-52".into(),
        offset: px(17.),
    };
    ctx.update(|cx| {
        chat.update(cx, |chat, cx| {
            assert!(chat.restore_position(&saved), "anchor in the middle page");
            cx.notify();
        })
    });
    settle(&mut ctx, window);
    let read = |ctx: &mut HeadlessAppContext| ctx.update(|cx| chat.read(cx).reading_position());
    assert_eq!(read(&mut ctx), Some(saved.clone()));
    for start in [16, 32, 48] {
        set_thread(&mut ctx, window, &app, page(start));
        assert_eq!(
            read(&mut ctx),
            Some(saved.clone()),
            "page beginning at {start}"
        );
    }
    ctx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-failed", cx)));
    settle(&mut ctx, window);
    ctx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    settle(&mut ctx, window);
    assert_eq!(read(&mut ctx), Some(saved));

    // No edge request on paint. The same list now pages in either direction on user input.
    let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let record = requests.clone();
    let _events = ctx.update(|cx| {
        cx.subscribe(&chat, move |_, event: &super::ChatEvent, _| {
            if let super::ChatEvent::History { action, .. } = event {
                record.borrow_mut().push(action.clone());
            }
        })
    });
    settle(&mut ctx, window);
    assert!(
        requests.borrow().is_empty(),
        "painting must not start a crawl"
    );
    for (row, delta, expected) in [
        (48, 10., super::HistoryAction::Older),
        (94, -10., super::HistoryAction::Newer),
    ] {
        ctx.update(|cx| {
            chat.update(cx, |chat, cx| {
                assert!(
                    chat.restore_position(&super::ReadingPosition {
                        item: format!("row-{row}"),
                        offset: px(0.)
                    }),
                    "jump near the page edge"
                );
                cx.notify();
            })
        });
        settle(&mut ctx, window);
        requests.borrow_mut().clear();
        scroll_timeline(&mut ctx, window, delta);
        assert!(
            requests.borrow().contains(&expected),
            "request {expected:?} on scroll"
        );
    }
}

/// Pausing stationary on `LoadEarlier` (full or partial) must preserve every shared row's exact
/// viewport Y across `loading_earlier` toggles, older-page prepends, and `LoadEarlier` removal.
#[test]
fn stationary_pause_on_load_earlier_keeps_painted_rows_still_across_prepend_and_disappearance() {
    fn page(start: usize, end: usize, has_more: bool, loading: bool) -> ThreadState {
        let mut thread = ThreadState::new("thread-selected");
        thread.synchronized = true;
        thread.has_more_history = has_more;
        thread.loading_earlier = loading;
        thread.entries = (start..end)
            .map(|n| assistant(&format!("row-{n}"), LONG, &format!("run-{n}")))
            .collect();
        thread
    }

    let mut ctx = headless();
    let (window, app) = open(&mut ctx, "dark-ocean", page(32, 64, true, false));
    let chat = ctx.update(|cx| app.read(cx).chat_for_test());

    // Position flush on `LoadEarlier` at ix 0 (zero input from here on).
    ctx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.set_scroll_top_for_test(
                gpui_kit::ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                },
                cx,
            );
        });
    });
    settle(&mut ctx, window);

    let pos = ctx
        .update(|cx| chat.read(cx).reading_position())
        .unwrap_or_else(|| panic!("reading position while paused on LoadEarlier"));
    assert_eq!(
        pos.item, "row-32",
        "anchors to first real item below LoadEarlier"
    );
    assert!(
        pos.offset < px(-20.),
        "records negative offset from measured LoadEarlier height, got {:?}",
        pos.offset
    );

    let capture_tops = |ctx: &mut HeadlessAppContext, ids: &[&str]| -> Vec<(String, f32)> {
        ctx.update(|cx| {
            let view = chat.read(cx);
            ids.iter()
                .map(|id| {
                    let bounds = view
                        .entry_bounds_for_test(id)
                        .unwrap_or_else(|| panic!("expected painted bounds for {id}"));
                    ((*id).to_owned(), f32::from(bounds.top()))
                })
                .collect()
        })
    };

    let shared = ["row-32", "row-33", "row-34"];
    let before = capture_tops(&mut ctx, &shared);

    // 1. Toggling `loading_earlier = true` must not shift any painted row.
    set_thread(&mut ctx, window, &app, page(32, 64, true, true));
    let during_load = capture_tops(&mut ctx, &shared);
    for ((id, y0), (_, y1)) in before.iter().zip(&during_load) {
        assert!(
            (y1 - y0).abs() <= 0.5,
            "{id} jumped from {y0} to {y1} when loading_earlier toggled"
        );
    }

    // 2. Prepending an older page (with LoadEarlier still present) must keep every shared row at
    //    its exact screen Y and fill the space above row-32 with row-31 (no blank gap).
    set_thread(&mut ctx, window, &app, page(16, 64, true, false));
    let after_prepend = capture_tops(&mut ctx, &shared);
    for ((id, y0), (_, y1)) in before.iter().zip(&after_prepend) {
        assert!(
            (y1 - y0).abs() <= 0.5,
            "{id} jumped from {y0} to {y1} on stationary older-page prepend"
        );
    }
    let scroll_after = ctx.update(|cx| chat.read(cx).scroll_top_for_test());
    assert!(
        scroll_after.item_ix > 0,
        "resolved anchor must move off LoadEarlier into the newly prepended rows: {scroll_after:?}"
    );
    let row_31 = ctx
        .update(|cx| chat.read(cx).entry_bounds_for_test("row-31"))
        .unwrap_or_else(|| panic!("newly prepended row-31 fills the space above row-32"));
    assert!(
        f32::from(row_31.bottom()) <= after_prepend[0].1 + 0.5,
        "row-31 bottom ({:?}) sits directly above row-32 top ({})",
        row_31.bottom(),
        after_prepend[0].1
    );

    // 3. Partial `LoadEarlier` visibility + final page arrival (`has_more_history = false`,
    //    `LoadEarlier` disappears): shared rows still keep their exact screen Y.
    ctx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.set_scroll_top_for_test(
                gpui_kit::ListOffset {
                    item_ix: 0,
                    offset_in_item: px(12.),
                },
                cx,
            );
        });
    });
    settle(&mut ctx, window);
    let partial_pos = ctx
        .update(|cx| chat.read(cx).reading_position())
        .unwrap_or_else(|| panic!("reading position on partial LoadEarlier"));
    assert_eq!(
        partial_pos.item, "row-16",
        "anchors to row-16 below partial LoadEarlier"
    );
    assert!(
        partial_pos.offset < px(0.) && partial_pos.offset > pos.offset,
        "partial LoadEarlier offset ({:?}) should be strictly between full ({:?}) and 0",
        partial_pos.offset,
        pos.offset
    );
    let partial_shared = ["row-16", "row-17", "row-18"];
    let before_final = capture_tops(&mut ctx, &partial_shared);
    set_thread(&mut ctx, window, &app, page(0, 64, false, false));
    let after_final = capture_tops(&mut ctx, &partial_shared);
    for ((id, y0), (_, y1)) in before_final.iter().zip(&after_final) {
        assert!(
            (y1 - y0).abs() <= 0.5,
            "{id} jumped from {y0} to {y1} when partial LoadEarlier disappeared on final page"
        );
    }

    // 4. `LoadEarlier` disappearing with 0 prepended rows clamps cleanly to top `(0, 0)`.
    set_thread(&mut ctx, window, &app, page(0, 32, true, false));
    ctx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.set_scroll_top_for_test(
                gpui_kit::ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                },
                cx,
            );
        });
    });
    settle(&mut ctx, window);
    set_thread(&mut ctx, window, &app, page(0, 32, false, false));
    let clamped = ctx.update(|cx| chat.read(cx).scroll_top_for_test());
    assert_eq!(
        clamped,
        gpui_kit::ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        },
        "empty final page clamps cleanly to list top without leaving a blank gap"
    );
}

/// Prefetch triggers early enough for typical turns, short turns, and oversized partial turns
/// without firing on open or evicting the reader's visible page when 3 pages are retained.
#[test]
fn older_prefetch_triggers_early_for_typical_short_and_partial_turns() {
    let mut ctx = headless();

    // Case 1: 10 typical multi-row turns (like `pager`). Opening at tail fires nothing;
    // scrolling up with 6 turns still above triggers `Older` ahead of delayed responses.
    let mut typical = ThreadState::new("thread-selected");
    typical.synchronized = true;
    typical.has_more_history = true;
    for turn in 0..12 {
        let run = format!("run-{turn}");
        typical
            .entries
            .push(user(&format!("u-{turn}"), &format!("Turn {turn}"), &run));
        typical
            .entries
            .push(assistant(&format!("a-{turn}"), LONG, &run));
    }
    let (window, app) = open(&mut ctx, "dark-ocean", typical);
    let chat = ctx.update(|cx| app.read(cx).chat_for_test());
    let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let record = requests.clone();
    let _events = ctx.update(|cx| {
        cx.subscribe(&chat, move |_, event: &super::ChatEvent, _| {
            if let super::ChatEvent::History { action, .. } = event {
                record.borrow_mut().push(action.clone());
            }
        })
    });
    settle(&mut ctx, window);
    assert!(
        requests.borrow().is_empty(),
        "opening at tail must not prefetch"
    );
    ctx.update(|cx| {
        chat.update(cx, |chat, cx| {
            assert!(
                chat.restore_position(&super::ReadingPosition {
                    item: "u-6".into(),
                    offset: px(0.),
                }),
                "anchor at turn 6 (6 turns remaining above)"
            );
            cx.notify();
        });
    });
    settle(&mut ctx, window);
    requests.borrow_mut().clear();
    scroll_timeline(&mut ctx, window, 10.);
    assert!(
        requests.borrow().contains(&super::HistoryAction::Older),
        "typical turns should prefetch with 6 turns still above the reader"
    );

    // Case 2: 40 short 1-line turns. Even with 10 turns above (> PREFETCH_TURNS),
    // the vertical runway is well below PREFETCH_RUNWAY_PX so prefetch fires early.
    let mut short = ThreadState::new("thread-selected");
    short.synchronized = true;
    short.has_more_history = true;
    for turn in 0..40 {
        let run = format!("short-{turn}");
        short.entries.push(user(&format!("su-{turn}"), "ok", &run));
        short
            .entries
            .push(assistant(&format!("sa-{turn}"), "done", &run));
    }
    set_thread(&mut ctx, window, &app, short);
    ctx.update(|cx| {
        chat.update(cx, |chat, cx| {
            assert!(
                chat.restore_position(&super::ReadingPosition {
                    item: "su-10".into(),
                    offset: px(0.),
                }),
                "anchor with 10 short turns above"
            );
            cx.notify();
        });
    });
    settle(&mut ctx, window);
    requests.borrow_mut().clear();
    scroll_timeline(&mut ctx, window, 10.);
    assert!(
        requests.borrow().contains(&super::HistoryAction::Older),
        "short turns should prefetch by vertical runway before reaching 6 turns"
    );

    // Case 3: Oversized partial turn (no user prompt loaded yet, long assistant content).
    let mut partial = ThreadState::new("thread-selected");
    partial.synchronized = true;
    partial.has_more_history = true;
    let giant = format!("{LONG}\n\n{LONG}\n\n{LONG}\n\n{LONG}\n\n{LONG}");
    for idx in 0..8 {
        partial
            .entries
            .push(assistant(&format!("pa-{idx}"), &giant, "partial-run"));
    }
    set_thread(&mut ctx, window, &app, partial);
    requests.borrow_mut().clear();
    scroll_timeline(&mut ctx, window, 40.);
    assert!(
        requests.borrow().contains(&super::HistoryAction::Older),
        "oversized partial turn with 0 loaded prompts should prefetch on first upward scroll"
    );
}

/// A streaming response that grows past the viewport height (pushing the active turn's user
/// bubble above `logical_scroll_top`) must keep the exact `28px` end gap without triggering a
/// runaway padding feedback loop, and scrolling up while working or across the user bubble
/// re-entering the viewport must stay smooth with no jump.
#[test]
fn tall_streaming_turn_past_viewport_keeps_end_gap_and_scrolls_smoothly() {
    let mut ctx = headless();
    let (window, app) = open(&mut ctx, "dark-ocean", idle_thread());

    let mut t = idle_thread();
    t.working = true;
    t.entries.push(user(
        "u-tall",
        "Write a detailed multi-paragraph explanation.",
        "run-tall",
    ));
    set_thread(&mut ctx, window, &app, t.clone());
    assert_gap(
        gap_below(&mut ctx, window, "timeline-thinking"),
        28.0,
        "new turn initializes cleanly at 28px end gap",
    );

    // Grow the streaming assistant response paragraph by paragraph so `u-tall` first reaches the
    // very top of the viewport (where `actual_tail_px` exceeds viewport height by
    // `user_space_below`) and then scrolls completely above `logical_scroll_top`.
    let mut body = String::new();
    for step in 1..=10 {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(&format!("Paragraph {step}. {LONG}"));
        let entry = TimelineEntry::Assistant {
            id: "a-tall".into(),
            markdown: body.clone(),
            streaming: true,
            created_at: None,
            run_id: Some("run-tall".into()),
            status: ItemStatus::Running,
        };
        if step == 1 {
            t.entries.push(entry);
        } else if let Some(last) = t.entries.last_mut() {
            *last = entry;
        }
        set_thread(&mut ctx, window, &app, t.clone());
    }

    let chat = ctx.update(|cx| app.read(cx).chat_for_test());
    let u_tall_offscreen = ctx.update(|cx| {
        let view = chat.read(cx);
        let top_ix = view.scroll_top_for_test().item_ix;
        view.find_user_item_index("u-tall")
            .is_some_and(|u_ix| u_ix < top_ix)
    });
    assert!(
        u_tall_offscreen,
        "expected tall streaming reply to push u-tall above logical_scroll_top"
    );
    assert_gap(
        gap_below(&mut ctx, window, "assistant-meta-reserve-a-tall"),
        28.0,
        "tall streaming reply past viewport must sit at 28px end gap (no runaway padding)",
    );

    // Scroll up incrementally while still `working == true` until `u-tall` re-enters the viewport.
    // Neither scrolling up while off-screen nor crossing `u-tall` may inflate padding or jump.
    let mut prev_offset = ctx.update(|cx| f32::from(chat.read(cx).timeline_scroll_for_test().y));
    let mut saw_u_tall_again = false;
    for step in 0..12 {
        scroll_timeline(&mut ctx, window, 120.0);
        let next_offset = ctx.update(|cx| f32::from(chat.read(cx).timeline_scroll_for_test().y));
        let delta = next_offset - prev_offset;
        assert!(
            delta > 0.0 && delta <= 160.0,
            "upward scroll step {step} jumped unexpectedly (prev={prev_offset}, next={next_offset}, delta={delta})"
        );
        prev_offset = next_offset;
        if ctx.update(|cx| chat.read(cx).entry_bounds_for_test("u-tall").is_some()) {
            saw_u_tall_again = true;
            break;
        }
    }
    assert!(
        saw_u_tall_again,
        "expected upward scrolling to bring u-tall back into view"
    );

    // Finish the turn and return to the tail: final message must still sit cleanly at 28px.
    t.working = false;
    if let Some(last) = t.entries.last_mut() {
        *last = assistant("a-tall", &body, "run-tall");
    }
    set_thread(&mut ctx, window, &app, t);
    ctx.update(|cx| chat.update(cx, |chat, cx| chat.follow_latest(cx)));
    settle(&mut ctx, window);
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-a-tall"),
        28.0,
        "finished tall reply must sit at 28px end gap",
    );
}

/// Scrolling up immediately after a streaming update splices a new item after a tall assistant
/// row (before the next prepaint runs) must not clamp/jump upward due to zeroed `size_hint`s.
#[test]
fn scrolling_up_immediately_after_tail_splice_does_not_clamp_jump() {
    let mut ctx = headless();
    let mut t = idle_thread();
    t.working = true;
    t.entries
        .push(user("u-2", "Stream a long answer.", "run-2"));
    let tall_body = (1..=10)
        .map(|n| format!("Section {n}. {LONG}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    t.entries.push(TimelineEntry::Assistant {
        id: "a-2".into(),
        markdown: tall_body,
        streaming: true,
        created_at: None,
        run_id: Some("run-2".into()),
        status: ItemStatus::Running,
    });
    let (window, app) = open(&mut ctx, "dark-ocean", t.clone());
    let chat = ctx.update(|cx| app.read(cx).chat_for_test());

    // Position the reader slightly scrolled up inside the tall assistant message.
    scroll_timeline(&mut ctx, window, 40.0);
    let top_before = ctx.update(|cx| {
        chat.read(cx)
            .entry_bounds_for_test("a-2")
            .unwrap_or_else(|| panic!("expected a-2 bounds before splice"))
            .top()
    });
    let scroll_top_before = ctx.update(|cx| chat.read(cx).scroll_top_for_test());

    // Deliver a streaming transition that changes item count (`a-2` gains a trailing live tool
    // row + `Working`, so `a-2`'s `next_lead` changes and `old_span != new_span`) WITHOUT calling
    // `settle` before dispatching a tiny upward trackpad scroll event.
    t.entries
        .push(tool("t-2", "cargo test", ItemStatus::Running));
    timing(&mut t, "t-2", 0, false);
    t.revision = 999;
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test("thread-selected".to_owned(), t, cx);
        });
    });

    // Dispatch a small 16px upward scroll directly on the pre-paint listener (simulating a
    // trackpad event arriving between `set_thread` and the next frame's `List::prepaint`).
    let at = Point::new(px(WIDTH_PX / 2.0 + 120.0), px(HEIGHT_PX / 3.0));
    ctx.update_window(window, |_, w, c| {
        w.dispatch_event(
            gpui_kit::InputEvent::to_platform_input(gpui_kit::ScrollEvent {
                position: at,
                delta: gpui_kit::ScrollDelta::Pixels(Point::new(px(0.0), px(16.0))),
                modifiers: w.modifiers(),
                touch_phase: gpui_kit::TouchPhase::Moved,
                ..Default::default()
            }),
            c,
        );
    })
    .unwrap_or_else(|error| panic!("no scroll: {error}"));
    settle(&mut ctx, window);

    let top_after = ctx.update(|cx| {
        chat.read(cx)
            .entry_bounds_for_test("a-2")
            .unwrap_or_else(|| panic!("expected a-2 bounds after splice"))
            .top()
    });
    let scroll_top_after = ctx.update(|cx| chat.read(cx).scroll_top_for_test());
    // Scrolling up by +16px moves `a-2`'s top DOWN on screen by ~+16px (never a massive clamp jump).
    let dy_on_screen = f32::from(top_after - top_before);
    assert!(
        (8.0..=32.0).contains(&dy_on_screen),
        "small upward scroll right after tail splice must move smoothly by ~16px \
         (top {top_before:?} -> {top_after:?}, dy={dy_on_screen}, \
         scroll_top {scroll_top_before:?} -> {scroll_top_after:?})"
    );
}

/// When an active turn has a still-running tool (e.g. a waiting `schedule` timer) before a
/// trailing assistant reply, the earlier work group folds into `"Worked"` above the reply and
/// `"Working for …"` + the shimmering active tool render below the reply at the `28px` end gap.
#[test]
fn running_tool_before_reply_folds_above_and_shows_working_tool_below_reply() {
    let mut ctx = headless();
    let mut t = idle_thread();
    t.working = true;
    t.entries.push(user("u-sched", "Monitor PRs.", "run-sched"));
    t.entries.push(thinking(
        "th-sched",
        "A lingering task instance has been running for ten minutes.",
        false,
    ));
    t.entries
        .push(tool("t-sched", "schedule", ItemStatus::Running));
    t.entries.push(assistant(
        "a-pulse",
        "Option 1 pulse: next sweep in 4m.",
        "run-sched",
    ));
    timing(&mut t, "th-sched", 0, true);
    timing(&mut t, "t-sched", 1_000, false);

    let (window, _app) = open(&mut ctx, "dark-ocean", t);
    assert!(
        has_element(&mut ctx, window, "work-header-work-group-th-sched"),
        "work group before a reply must fold into a Worked header"
    );
    assert!(
        !has_element(&mut ctx, window, "live-work-work-group-th-sched"),
        "work group before a reply must not render as an unheaded live work block"
    );
    assert!(
        has_element(&mut ctx, window, "timeline-working"),
        "active turn with a running tool must show Working below the trailing reply"
    );
    assert!(
        has_element(&mut ctx, window, "timeline-working-tool-t-sched"),
        "active running tool must surface under Working below the trailing reply"
    );

    let fold = bounds_by_id(&mut ctx, window, "work-header-work-group-th-sched");
    let reply = bounds_by_id(&mut ctx, window, "assistant-text-a-pulse");
    let working = bounds_by_id(&mut ctx, window, "timeline-working");
    let active_tool = bounds_by_id(&mut ctx, window, "timeline-working-tool-t-sched");
    assert!(
        fold.bottom() < reply.top(),
        "folded Worked header ({fold:?}) must sit above the assistant reply ({reply:?})"
    );
    assert!(
        working.top() > reply.bottom(),
        "Working header ({working:?}) must sit below the assistant reply ({reply:?})"
    );
    assert!(
        active_tool.top() >= working.bottom(),
        "running tool row ({active_tool:?}) must sit beneath Working ({working:?})"
    );
    assert_gap(
        gap_below(&mut ctx, window, "timeline-working-tool-t-sched"),
        28.0,
        "trailing running tool under Working must sit at 28px above the composer",
    );
}

/// First-frame anti-flicker invariant: after every live state transition, Frame 1's layout bounds
/// match Frame 6's bounds (zero frame-to-frame feedback loops or 1-frame bounces).
#[test]
fn one_frame_is_enough_across_live_turn_lifecycle() {
    let mut ctx = headless();
    let (window, app) = open(&mut ctx, "dark-ocean", idle_thread());
    let mut t = idle_thread();
    t.working = true;
    t.entries
        .push(user("u-f1", "Check one-frame stability.", "run-f1"));

    let assert_single_frame =
        |ctx: &mut HeadlessAppContext, t: &ThreadState, anchor_id: &str, label: &str| {
            set_thread_no_paint(ctx, &app, t.clone());
            draw_one_frame(ctx, window);
            let frame1_anchor = bounds_by_id(ctx, window, anchor_id);
            let frame1_gap = gap_below(ctx, window, anchor_id);
            assert_gap(frame1_gap, 28.0, &format!("{label} (frame 1)"));

            for _ in 0..5 {
                draw_one_frame(ctx, window);
            }
            let frame6_anchor = bounds_by_id(ctx, window, anchor_id);
            let dy = f32::from((frame6_anchor.bottom() - frame1_anchor.bottom()).abs());
            assert!(
                dy <= 0.5,
                "{label}: Frame 1 ({:?}) disagreed with Frame 6 ({:?}) by {dy}px",
                frame1_anchor,
                frame6_anchor
            );
        };

    // 1. Working + Thinking (1-row).
    assert_single_frame(&mut ctx, &t, "timeline-thinking", "initial working");

    // 2. First thought text (2-row).
    t.entries
        .push(thinking("th-f1", "Reading the layout stack.", true));
    timing(&mut t, "th-f1", 0, false);
    assert_single_frame(&mut ctx, &t, "live-status-th-f1", "first thought");

    // 3. New empty streaming thought (must NOT drop status row or shift!).
    t.entries.push(thinking("th-f2", "", true));
    timing(&mut t, "th-f2", 1_000, false);
    assert_single_frame(&mut ctx, &t, "live-status-th-f2", "empty second thought");

    // 4. Tool running.
    t.entries
        .push(tool("tl-f1", "cargo test -p conn-app", ItemStatus::Running));
    timing(&mut t, "tl-f1", 2_000, false);
    assert_single_frame(&mut ctx, &t, "live-tool-tl-f1", "running tool");

    // 5. Streaming reply.
    *t.entries.last_mut().unwrap() = tool("tl-f1", "cargo test -p conn-app", ItemStatus::Completed);
    timing(&mut t, "tl-f1", 2_000, true);
    t.entries.push(TimelineEntry::Assistant {
        id: "a-f1".into(),
        markdown: "Everything settled on Frame 1.".into(),
        streaming: true,
        created_at: None,
        run_id: Some("run-f1".into()),
        status: ItemStatus::Running,
    });
    assert_single_frame(
        &mut ctx,
        &t,
        "assistant-meta-reserve-a-f1",
        "streaming reply",
    );

    // 6. Done.
    t.working = false;
    *t.entries.last_mut().unwrap() = assistant("a-f1", "Everything settled on Frame 1.", "run-f1");
    assert_single_frame(&mut ctx, &t, "assistant-actions-a-f1", "completed reply");
}

/// Regression for the 797px screenshot void: a typed optimistic send that gets a same-ID server
/// echo and a tall 600px reply, followed by a server-delivered delegated-task user entry while
/// working, must NEVER inherit any prior turn's height as blank padding.
#[test]
fn server_delivered_turn_after_optimistic_turn_keeps_end_gap() {
    let mut ctx = headless();
    let (window, app) = open(&mut ctx, "dark-ocean", idle_thread());
    let chat = ctx.update(|cx| app.read(cx).chat_for_test());

    // 1. Local optimistic send (`turn-item:msg-1`).
    let opt = user("turn-item:msg-1", "Run the full suite.", "run-opt");
    let mut t = idle_thread();
    ctx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.set_optimistic_sends(vec![opt.clone()], Some(&t), cx);
        });
    });
    settle(&mut ctx, window);

    // 2. Server echo with the SAME id + tall ~600px reply that stays below viewport height.
    t.working = true;
    t.entries.push(opt);
    let tall_reply = format!("{LONG}\n\n{LONG}\n\n{LONG}");
    t.entries.push(assistant("a-opt", &tall_reply, "run-opt"));
    set_thread(&mut ctx, window, &app, t.clone());
    t.working = false;
    set_thread(&mut ctx, window, &app, t.clone());
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-a-opt"),
        28.0,
        "tall reply ends cleanly at 28px",
    );

    // 3. Server-delivered delegated-task result arrives as a new user entry with `working = true`
    //    and a 2-row live chain-of-thought (matching the user screenshot).
    t.working = true;
    t.entries.push(TimelineEntry::User {
        id: "turn-item:delegated-1".into(),
        text: "Delegated task \"Option 1 · Implement #1114\" [completed]: Pushed PR #1056.".into(),
        created_by_agent: false,
        sender: None,
        created_at: None,
        attachments: Vec::new(),
        is_steer: false,
        review_comments: Vec::new(),
        run_id: Some("run-del".into()),
    });
    t.entries.push(thinking(
        "th-del",
        "Combined implementation pushes successfully without conflict, clearing legacy monolithic documentation structures and validating regenerated shards.",
        true,
    ));
    timing(&mut t, "th-del", 0, false);
    set_thread(&mut ctx, window, &app, t);

    assert_gap(
        gap_below(&mut ctx, window, "live-status-th-del"),
        28.0,
        "server-delivered turn after tall optimistic turn must sit at 28px (no 600px+ void)",
    );
}

/// Regression for 2-row <-> 1-row chain-of-thought flicker:
/// Thought A (text) -> new empty streaming Thought B -> Thought B gets text -> Tool running ->
/// Tool completed -> Thought C (empty) keeps exact constant height and NEVER drops the status row.
#[test]
fn live_thought_transitions_never_flicker_or_drop_status() {
    let mut ctx = headless();
    let (window, app) = open(&mut ctx, "dark-ocean", idle_thread());

    let mut t = idle_thread();
    t.working = true;
    t.entries.push(user("u-th", "Inspect timeline.", "run-th"));
    t.entries
        .push(thinking("th-a", "Reading the timeline layout.", true));
    timing(&mut t, "th-a", 0, false);
    set_thread(&mut ctx, window, &app, t.clone());

    let header_y0 = f32::from(bounds_by_id(&mut ctx, window, "timeline-working").top());
    let status_y0 = f32::from(bounds_by_id(&mut ctx, window, "live-status-th-a").bottom());
    let u_bottom0 = f32::from(bounds_by_id(&mut ctx, window, "user-actions-u-th").bottom());

    // Step 1: Append a brand-new EMPTY streaming thought `th-b` while `th-a` has text.
    // Previously `thought_is_status` evaluated to `false` and DROPPED row 2!
    t.entries.push(thinking("th-b", "", true));
    timing(&mut t, "th-b", 1_000, false);
    set_thread_no_paint(&mut ctx, &app, t.clone());
    draw_one_frame(&mut ctx, window);
    assert!(
        has_element(&mut ctx, window, "live-thought-th-a"),
        "previous thought preview stays visible while new thought starts empty"
    );
    assert!(
        has_element(&mut ctx, window, "live-status-th-b"),
        "Thinking status row must NEVER disappear when an empty new thought begins"
    );
    let header_y1 = f32::from(bounds_by_id(&mut ctx, window, "timeline-working").top());
    let status_y1 = f32::from(bounds_by_id(&mut ctx, window, "live-status-th-b").bottom());
    assert!(
        (header_y1 - header_y0).abs() <= 0.5 && (status_y1 - status_y0).abs() <= 0.5,
        "empty new thought must cause 0px movement (header {header_y0}->{header_y1}, status {status_y0}->{status_y1})"
    );

    // Step 2: `th-b` streams a long multi-clause thought.
    *t.entries.last_mut().unwrap() = thinking(
        "th-b",
        "Analyzing every single virtualized item height across the timeline without any sentence punctuation so it would have wrapped onto multiple lines previously",
        true,
    );
    set_thread_no_paint(&mut ctx, &app, t.clone());
    draw_one_frame(&mut ctx, window);
    let header_y2 = f32::from(bounds_by_id(&mut ctx, window, "timeline-working").top());
    let u_bottom2 = f32::from(bounds_by_id(&mut ctx, window, "user-actions-u-th").bottom());
    assert!(
        (header_y2 - header_y0).abs() <= 0.5 && (u_bottom2 - u_bottom0).abs() <= 0.5,
        "streaming thought text must cause 0px movement ({header_y0}->{header_y2}, {u_bottom0}->{u_bottom2})"
    );

    // Step 3: Tool runs in activity slot (replaces `Thinking`, keeps exact same 24px height).
    t.entries
        .push(tool("tl-1", "rg TurnTailReserve", ItemStatus::Running));
    timing(&mut t, "tl-1", 2_000, false);
    set_thread_no_paint(&mut ctx, &app, t.clone());
    draw_one_frame(&mut ctx, window);
    let header_y3 = f32::from(bounds_by_id(&mut ctx, window, "timeline-working").top());
    let tool_y3 = f32::from(bounds_by_id(&mut ctx, window, "live-tool-tl-1").bottom());
    assert!(
        (header_y3 - header_y0).abs() <= 0.5 && (tool_y3 - status_y0).abs() <= 0.5,
        "tool activity must keep exact 2-row height (header {header_y0}->{header_y3}, bottom {status_y0}->{tool_y3})"
    );
}

/// Regression for upward scroll jump: an older history page arriving between paint and the next
/// wheel event must NEVER shift the painted wheel basis onto the wrong row.
#[test]
fn wheel_between_prepend_and_paint_does_not_jump() {
    fn page(start: usize, end: usize) -> ThreadState {
        let mut t = ThreadState::new("thread-selected");
        t.synchronized = true;
        t.has_more_history = start > 0;
        t.entries = (start..end)
            .map(|n| assistant(&format!("row-{n}"), LONG, &format!("run-{n}")))
            .collect();
        t
    }

    let mut ctx = headless();
    let (window, app) = open(&mut ctx, "dark-ocean", page(20, 40));
    let chat = ctx.update(|cx| app.read(cx).chat_for_test());

    // Detach into reading mode near row-28.
    ctx.update(|cx| {
        chat.update(cx, |chat, cx| {
            assert!(chat.restore_position(&super::ReadingPosition {
                item: "row-28".into(),
                offset: px(20.),
            }));
            cx.notify();
        });
    });
    settle(&mut ctx, window);

    let top_before = ctx.update(|cx| {
        chat.read(cx)
            .entry_bounds_for_test("row-28")
            .unwrap_or_else(|| panic!("expected row-28 bounds"))
            .top()
    });

    // Deliver a 20-row prepend WITHOUT drawing a frame before dispatching a 16px upward wheel.
    set_thread_no_paint(&mut ctx, &app, page(0, 40));
    let at = Point::new(px(WIDTH_PX / 2.0 + 120.0), px(HEIGHT_PX / 3.0));
    ctx.update_window(window, |_, w, c| {
        w.dispatch_event(
            gpui_kit::InputEvent::to_platform_input(gpui_kit::ScrollEvent {
                position: at,
                delta: gpui_kit::ScrollDelta::Pixels(Point::new(px(0.0), px(16.0))),
                modifiers: w.modifiers(),
                touch_phase: gpui_kit::TouchPhase::Moved,
                ..Default::default()
            }),
            c,
        );
    })
    .unwrap_or_else(|error| panic!("no scroll: {error}"));
    settle(&mut ctx, window);

    let top_after = ctx.update(|cx| {
        chat.read(cx)
            .entry_bounds_for_test("row-28")
            .unwrap_or_else(|| panic!("expected row-28 bounds after prepend + wheel"))
            .top()
    });
    let dy = f32::from(top_after - top_before);
    assert!(
        (8.0..=32.0).contains(&dy),
        "wheel between 20-row prepend and paint must move by ~16px, not jump (top {top_before:?}->{top_after:?}, dy={dy})"
    );
}

/// Regression for upward scroll jump when a trailing `LiveTail` disappears (e.g. running tool
/// below reply finishes) right before an upward wheel event.
#[test]
fn wheel_after_trailing_live_tail_disappears_does_not_jump() {
    let mut ctx = headless();
    let mut t = idle_thread();
    t.working = true;
    t.entries.push(user("u-sched", "Monitor.", "run-sched"));
    t.entries
        .push(tool("t-sched", "schedule", ItemStatus::Running));
    timing(&mut t, "t-sched", 0, false);
    let tall = (1..=6)
        .map(|n| format!("Update {n}. {LONG}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    t.entries.push(assistant("a-sched", &tall, "run-sched"));
    let (window, app) = open(&mut ctx, "dark-ocean", t.clone());
    let chat = ctx.update(|cx| app.read(cx).chat_for_test());

    // Scroll up 120px inside the tall reply.
    scroll_timeline(&mut ctx, window, 120.0);
    let top_before = ctx.update(|cx| {
        chat.read(cx)
            .entry_bounds_for_test("a-sched")
            .unwrap_or_else(|| panic!("expected a-sched bounds"))
            .top()
    });

    // End the turn so trailing `LiveTail` disappears, WITHOUT painting before a 16px upward wheel.
    t.working = false;
    t.revision = 555;
    set_thread_no_paint(&mut ctx, &app, t);

    let at = Point::new(px(WIDTH_PX / 2.0 + 120.0), px(HEIGHT_PX / 3.0));
    ctx.update_window(window, |_, w, c| {
        w.dispatch_event(
            gpui_kit::InputEvent::to_platform_input(gpui_kit::ScrollEvent {
                position: at,
                delta: gpui_kit::ScrollDelta::Pixels(Point::new(px(0.0), px(16.0))),
                modifiers: w.modifiers(),
                touch_phase: gpui_kit::TouchPhase::Moved,
                ..Default::default()
            }),
            c,
        );
    })
    .unwrap_or_else(|error| panic!("no scroll: {error}"));
    settle(&mut ctx, window);

    let top_after = ctx.update(|cx| {
        chat.read(cx)
            .entry_bounds_for_test("a-sched")
            .unwrap_or_else(|| panic!("expected a-sched bounds after completion + wheel"))
            .top()
    });
    let dy = f32::from(top_after - top_before);
    assert!(
        (8.0..=32.0).contains(&dy),
        "wheel after trailing LiveTail disappears must move by ~16px, not jump (dy={dy})"
    );
}

/// Nudging upward on a short non-overflowing thread with no older history must not strand the
/// thread out of `Follow` mode once new messages overflow the viewport.
#[test]
fn short_thread_keeps_following_after_upward_nudge() {
    let mut ctx = headless();
    let mut t = ThreadState::new("thread-selected");
    t.synchronized = true;
    t.entries = vec![
        user("u-s1", "Hi", "run-1"),
        assistant("a-s1", "Hello!", "run-1"),
    ];
    let (window, app) = open(&mut ctx, "dark-ocean", t.clone());

    // Upward wheel on a fully loaded short thread moves nothing -> keeps Follow.
    scroll_timeline(&mut ctx, window, 40.0);

    // Overflow the thread with replies; it must still follow the tail cleanly at 28px.
    for i in 2..=12 {
        let run = format!("run-{i}");
        t.entries.push(user(&format!("u-s{i}"), "More", &run));
        t.entries.push(assistant(&format!("a-s{i}"), LONG, &run));
    }
    set_thread(&mut ctx, window, &app, t);
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-a-s12"),
        28.0,
        "short thread still follows once it overflows after an upward nudge",
    );
}

/// A trailing pending approval renders zero height and must NEVER double the composer clearance.
#[test]
fn trailing_pending_approval_does_not_double_end_gap() {
    let mut ctx = headless();
    let mut t = idle_thread();
    t.entries.push(TimelineEntry::Approval {
        id: "ap-1".into(),
        title: "Run shell command".into(),
        detail: Some("rm -rf /tmp/foo".into()),
    });
    let (window, _app) = open(&mut ctx, "dark-ocean", t);
    assert_gap(
        gap_below(&mut ctx, window, "assistant-actions-answer-1"),
        28.0,
        "trailing pending approval must keep exact 28px end gap (no double composer clearance)",
    );
}
