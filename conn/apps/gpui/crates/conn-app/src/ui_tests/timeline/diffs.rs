//! `diff` fences in the chat: drawn as the Diff panel's unified rows once closed, toggled to
//! source on their own, wrapped in either view, copied exactly and forgotten on a thread switch.

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Bounds, Pixels, TestAppContext};

use super::diagrams::{all_labelled, assistant, click_nth, clipboard, count, show, to_top};
use crate::chat::markdown::diff_fence_key;

use super::super::{mount_app, settle_timeline};

/// The example from #319. Its `+18,12` is one more than the 11 new lines it has.
const COALESCER: &str = "\
--- a/packages/client/src/stream/coalescer.ts
+++ b/packages/client/src/stream/coalescer.ts
@@ -18,9 +18,12 @@ export class FrameCoalescer {
   private schedule(): void {
     if (this.scheduled) return;
     this.scheduled = true;
-    setTimeout(() => {
+    requestAnimationFrame(() => {
       this.scheduled = false;
-      this.flushNow();
+      if (this.buffer.length > 0) {
+        this.flushNow();
+      }
     });
   }
 }";

const COALESCER_FRAME: &str = "Diff of packages/client/src/stream/coalescer.ts";
const COALESCER_FILE: &str = "Changes in packages/client/src/stream/coalescer.ts";

/// Two files without `diff --git`, the second with two hunks and a blank context line.
const TWO_FILES: &str = concat!(
    "--- a/src/one.rs\n+++ b/src/one.rs\n@@ -1,3 +1,3 @@\n fn one() {\n-    1\n+    2\n }\n",
    "--- a/docs/two.md\n+++ b/docs/two.md\n@@ -4,2 +4,3 @@\n # Two\n+More.\n \n",
    "@@ -20 +21 @@ ## End\n-old\n+new",
);

const HUNK_ONLY: &str = "@@ -7,2 +7,2 @@\n-a\n+b\n c";

/// A blank line without its space: the fence stays source.
const MISSING_PREFIX: &str = "--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\n\n-b\n+c";

/// A line of code in a thread.
const ROW_PX: f32 = 21.0;
/// The header row of a hunk: 3px padding above and below its line, and a 1px rule under it. The next
/// hunk's has a rule over it too.
const FIRST_HUNK_HEADER_PX: f32 = ROW_PX + 7.0;
const NEXT_HUNK_HEADER_PX: f32 = FIRST_HUNK_HEADER_PX + 1.0;

fn fence(language: &str, body: &str) -> String {
    format!("```{language}\n{body}\n```")
}

fn bounds(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> Bounds<Pixels> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.find_by_label(label).bounds()
    })
    .expect("mounted window")
}

fn height(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> f32 {
    f32::from(bounds(cx, window, label).size.height)
}

fn heights(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> Vec<f32> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .find_all_by_label(label)
            .iter()
            .map(|element| f32::from(element.bounds().size.height))
            .collect()
    })
    .expect("mounted window")
}

/// The example draws one file of 13 rows under its hunk header, in a card titled by its path;
/// Copy writes the fence body exactly in either view.
#[gpui_kit::test]
fn the_coalescer_diff_draws_thirteen_rows_and_copies_its_exact_source(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant(
            "m1",
            format!("Here:\n\n{}", fence("diff", COALESCER)),
            false,
        )],
    );
    settle_timeline(cx, window);

    assert_eq!(count(cx, window, COALESCER_FRAME), 1);
    assert_eq!(count(cx, window, COALESCER_FILE), 1);
    assert_eq!(count(cx, window, "Code block (diff)"), 0);
    assert_eq!(count(cx, window, "Show diff source"), 1);
    assert_eq!(count(cx, window, "Toggle word wrap"), 1, "Wrap on the rows");
    assert_eq!(
        height(cx, window, COALESCER_FILE),
        FIRST_HUNK_HEADER_PX + 13.0 * ROW_PX,
        "a hunk header and 13 rows"
    );
    let card = bounds(cx, window, COALESCER_FRAME);
    let file = bounds(cx, window, COALESCER_FILE);
    assert!(card.contains(&file.origin) && file.right() <= card.right());

    click_nth(cx, window, "Copy code", 0);
    assert_eq!(clipboard(cx).as_deref(), Some(COALESCER));

    click_nth(cx, window, "Show diff source", 0);
    assert_eq!(count(cx, window, COALESCER_FRAME), 0);
    assert_eq!(count(cx, window, "Code block (diff)"), 1);
    assert_eq!(count(cx, window, "Show diff preview"), 1);
    // The block was just copied: its button says so in either view, and copies again.
    cx.update(|cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(String::new())));
    click_nth(cx, window, "Code copied", 0);
    let copied = clipboard(cx).unwrap_or_default();
    assert_eq!(copied, COALESCER);
    assert!(copied.contains("@@ -18,9 +18,12 @@ export class FrameCoalescer {"));

    click_nth(cx, window, "Show diff preview", 0);
    assert_eq!(count(cx, window, COALESCER_FRAME), 1);
}

/// Several blocks toggle on their own; files and hunks all show; fences the adapter cannot
/// read in full, and other languages, stay plain code.
#[gpui_kit::test]
fn diff_blocks_toggle_on_their_own_and_unreadable_ones_stay_source(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let markdown = [
        fence("diff", TWO_FILES),
        fence("Diff title=\"fragment\"", HUNK_ONLY),
        fence("diff", MISSING_PREFIX),
        fence("patch", HUNK_ONLY),
        format!("~~~ diff\n{HUNK_ONLY}\n~~~"),
    ]
    .join("\n\nNext:\n\n");
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant("m1", markdown, false)],
    );
    settle_timeline(cx, window);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    to_top(cx, window, &chat);

    assert_eq!(count(cx, window, "Diff of 2 files"), 1);
    assert_eq!(count(cx, window, "Changes in src/one.rs"), 1);
    assert_eq!(count(cx, window, "Changes in docs/two.md"), 1);
    assert_eq!(count(cx, window, "Diff"), 2, "two unnamed fragments");
    assert_eq!(count(cx, window, "Changes"), 2);
    assert_eq!(count(cx, window, "Code block (diff)"), 1, "missing prefix");
    assert_eq!(count(cx, window, "Code block (patch)"), 1);
    assert_eq!(count(cx, window, "Show diff source"), 3);
    // Every file's rows: a titled file has its 30px title (and a rule above the second), then
    // each hunk header, ruled above and below, and its lines.
    assert_eq!(
        height(cx, window, "Changes in src/one.rs"),
        30.0 + NEXT_HUNK_HEADER_PX + 4.0 * ROW_PX
    );
    assert_eq!(
        height(cx, window, "Changes in docs/two.md"),
        31.0 + NEXT_HUNK_HEADER_PX + 3.0 * ROW_PX + NEXT_HUNK_HEADER_PX + 2.0 * ROW_PX
    );
    assert_eq!(
        heights(cx, window, "Changes"),
        [FIRST_HUNK_HEADER_PX + 3.0 * ROW_PX; 2]
    );

    // The middle unnamed block goes to source; the others keep their rows.
    let fragment = diff_fence_key("m1-b2", HUNK_ONLY);
    click_nth(cx, window, "Show diff source", 1);
    assert_eq!(count(cx, window, "Diff of 2 files"), 1);
    assert_eq!(count(cx, window, "Diff"), 1);
    assert_eq!(count(cx, window, "Code block (Diff)"), 1);
    assert_eq!(
        cx.read(|cx| chat.read(cx).diff_fence_state_sizes_for_test().0),
        1
    );
    to_top(cx, window, &chat);
    click_nth(cx, window, "Copy code", 1);
    assert_eq!(clipboard(cx).as_deref(), Some(HUNK_ONLY));
    click_nth(cx, window, "Show diff preview", 0);
    assert_eq!(count(cx, window, "Diff"), 2);
    assert!(
        cx.read(|cx| chat.read(cx).diff_fence_highlighted_for_test(&fragment))
            .is_some()
    );
}

/// Wrap folds long lines in the rows and in the source, and is the block's own.
#[gpui_kit::test]
fn wrap_folds_long_lines_in_both_views(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let long = format!(
        "--- a/long.ts\n+++ b/long.ts\n@@ -1 +1 @@\n-const short = 1;\n+const long = [{}];",
        (0..120)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant(
            "m1",
            format!("{}\n\n{}", fence("diff", &long), fence("diff", COALESCER)),
            false,
        )],
    );
    settle_timeline(cx, window);
    let unwrapped = height(cx, window, "Changes in long.ts");
    assert_eq!(unwrapped, FIRST_HUNK_HEADER_PX + 2.0 * ROW_PX);
    let card = bounds(cx, window, "Diff of long.ts");
    assert!(bounds(cx, window, "Changes in long.ts").right() <= card.right());

    click_nth(cx, window, "Toggle word wrap", 0);
    let wrapped = height(cx, window, "Changes in long.ts");
    assert!(wrapped > unwrapped + ROW_PX, "{wrapped} > {unwrapped}");
    assert_eq!(
        height(cx, window, COALESCER_FILE),
        FIRST_HUNK_HEADER_PX + 13.0 * ROW_PX,
        "the other block stays unwrapped"
    );

    // Source keeps the wrap, and its Wrap turns it off for the rows too.
    click_nth(cx, window, "Show diff source", 0);
    assert_eq!(count(cx, window, "Toggle word wrap"), 2);
    click_nth(cx, window, "Toggle word wrap", 0);
    click_nth(cx, window, "Show diff preview", 0);
    assert_eq!(height(cx, window, "Changes in long.ts"), unwrapped);
}

/// A streaming fence stays code until its closing line arrives; then it draws, and text that
/// streams after it keeps the block and its reading.
#[gpui_kit::test]
fn a_streaming_diff_stays_source_until_its_fence_closes(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let partial = COALESCER.lines().take(8).collect::<Vec<_>>().join("\n");
    for text in [
        "```diff\n".to_owned(),
        format!("```diff\n{partial}"),
        format!("```diff\n{COALESCER}\n``"),
    ] {
        show(
            cx,
            &app,
            "thread-selected",
            vec![assistant("m1", text.clone(), true)],
        );
        settle_timeline(cx, window);
        assert_eq!(count(cx, window, COALESCER_FRAME), 0, "{text:?}");
        assert_eq!(count(cx, window, "Show diff source"), 0, "{text:?}");
        assert_eq!(count(cx, window, "Code block (diff)"), 1, "{text:?}");
    }
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant("m1", fence("diff", COALESCER), true)],
    );
    settle_timeline(cx, window);
    assert_eq!(count(cx, window, COALESCER_FRAME), 1, "closed: drawn");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let key = diff_fence_key("m1-b0", COALESCER);
    let first = cx
        .read(|cx| chat.read(cx).diff_fence_highlighted_for_test(&key))
        .expect("highlighted");
    show(
        cx,
        &app,
        "thread-selected",
        vec![assistant(
            "m1",
            format!("{}\n\nThat is the change, and", fence("diff", COALESCER)),
            true,
        )],
    );
    settle_timeline(cx, window);
    assert_eq!(count(cx, window, COALESCER_FRAME), 1, "still drawn");
    let again = cx
        .read(|cx| chat.read(cx).diff_fence_highlighted_for_test(&key))
        .expect("highlighted");
    assert!(
        std::rc::Rc::ptr_eq(&first, &again),
        "the block kept its reading and highlighting while text streamed after it"
    );
}

/// A thread switch forgets source toggles and readings; coming back draws the rows again.
#[gpui_kit::test]
fn a_thread_switch_forgets_diff_state(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let entries = vec![assistant("m1", fence("diff", COALESCER), false)];
    show(cx, &app, "thread-selected", entries.clone());
    settle_timeline(cx, window);
    click_nth(cx, window, "Show diff source", 0);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    assert_eq!(
        cx.read(|cx| chat.read(cx).diff_fence_state_sizes_for_test()),
        (1, 1)
    );

    show(
        cx,
        &app,
        "thread-other",
        vec![assistant("o1", "Nothing here.".to_owned(), false)],
    );
    settle_timeline(cx, window);
    assert_eq!(
        cx.read(|cx| chat.read(cx).diff_fence_state_sizes_for_test()),
        (0, 0)
    );
    show(cx, &app, "thread-selected", entries);
    settle_timeline(cx, window);
    assert_eq!(count(cx, window, COALESCER_FRAME), 1, "drawn again");
    assert_eq!(count(cx, window, "Show diff preview"), 0);
    assert!(all_labelled(cx, window, "Code block (diff)").is_empty());
}
