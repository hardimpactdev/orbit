//! Mermaid fences in the Files panel's rendered Markdown: a workspace file and an Orbit document
//! draw them inline with the chat's card, each toggles and copies on its own, they open in the
//! diagram viewer and come back on close, and only blocks in or near the view hold a page.
//!
//! The window draws only the frames it asks for here ([`requested_frames`]), as an idle app
//! does, so a block that waits for a frame nobody requested stays visibly blank. Each block's
//! own buttons are found by its block id, never by label: the file's own controls share them.

use std::rc::Rc;

use conn_panel_files::FilesPanel;
use conn_panel_files::chat_mermaid::{self, PageMessage};
use conn_state::PanelSurface;
use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Pixels, SharedString, TestAppContext, point,
    px,
};

use crate::app::ConnMacApp;
use crate::chat::diagram::inline_pages_for_test;
use crate::chat::markdown::diagram_key;

use super::mount_app;
use super::timeline::diagrams::{all_labelled, click_at, click_nth, clipboard, count};

const SEQUENCE: &str = "sequenceDiagram
    participant A as Alpha
    participant B as Beta
    A->>B: Ping <b>&amp;</b>\t tab
    B-->>A: Pong";

const FLOW: &str = "flowchart TD
    A[Start] --> B{Ready?}
    B -->|yes| C[Ship]
    B -->|no| A";

const UNSUPPORTED: &str = "classDiagram\n    A <|-- B";

fn fence(body: &str) -> String {
    format!("```mermaid\n{body}\n```")
}

/// Lets the window draw only what it asks for: a frame when a view changed, and the frames its
/// views request for later, as the platform's frame source delivers them. Nothing forces a
/// redraw.
fn requested_frames(cx: &mut TestAppContext, window: AnyWindowHandle) {
    for _ in 0..4 {
        cx.update_window(window, |_, window, cx| {
            window.simulate_next_frame(cx);
        })
        .expect("mounted window");
        cx.run_until_parked();
    }
}

fn files_of(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Entity<FilesPanel> {
    cx.read(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .files_for_test()
    })
}

/// Shows `path` with `contents`, rendered, in the file tab.
fn show_file(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    files: &Entity<FilesPanel>,
    path: &str,
    contents: &str,
) {
    cx.update(|cx| {
        files.update(cx, |files, cx| {
            files.show_rendered_for_test(path, contents, cx);
        });
    });
    requested_frames(cx, window);
}

/// Opens the right panel's file tab on `path`, showing `contents` rendered.
fn open_file(
    cx: &mut TestAppContext,
    path: &str,
    contents: &str,
) -> (AnyWindowHandle, Entity<ConnMacApp>, Entity<FilesPanel>) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_surface(PanelSurface::File(path.to_owned()), cx);
        });
    });
    requested_frames(cx, window);
    let files = files_of(cx, &app);
    show_file(cx, window, &files, path, contents);
    (window, app, files)
}

/// The drawn blocks' keys, top to bottom.
fn keys(cx: &mut TestAppContext, files: &Entity<FilesPanel>) -> Vec<String> {
    cx.read(|cx| files.read(cx).diagrams_for_test().placed_keys())
}

fn block_of(key: &str) -> String {
    key.rsplit_once('@')
        .map_or(key, |(block, _)| block)
        .to_owned()
}

fn report(cx: &mut TestAppContext, files: &Entity<FilesPanel>, key: &str, message: PageMessage) {
    cx.update(|cx| {
        files.update(cx, |files, cx| files.diagram_page_message(key, message, cx));
    });
}

fn sizes(cx: &mut TestAppContext, files: &Entity<FilesPanel>) -> (usize, usize, usize) {
    cx.read(|cx| files.read(cx).diagrams_for_test().sizes())
}

/// Inline pages held now, beyond `base`.
fn held(base: usize) -> usize {
    inline_pages_for_test().1 - base
}

/// The element `id` in the last drawn frame.
fn find(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> Option<Bounds<Pixels>> {
    let id = SharedString::from(id.to_owned());
    cx.update_window(window, |_, window, _| {
        window.try_find(id).map(|element| element.bounds())
    })
    .expect("mounted window")
}

fn exists(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> bool {
    find(cx, window, id).is_some()
}

fn has_page(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) -> bool {
    exists(cx, window, &format!("diagram-page-{}", block_of(key)))
}

/// Clicks the pointer at the middle of element `id`, so whatever is drawn on top takes it.
fn click_id(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) {
    let bounds = find(cx, window, id).unwrap_or_else(|| panic!("no element {id}"));
    click_at(cx, window, bounds.center());
    requested_frames(cx, window);
}

/// Scrolls the Files preview so its view starts `top` pixels down the document.
fn scroll_to(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    files: &Entity<FilesPanel>,
    top: f32,
) {
    cx.update(|cx| {
        files.update(cx, |files, cx| {
            files
                .preview_scroll_for_test()
                .set_offset(point(px(0.0), px(-top)));
            cx.notify();
        });
    });
    requested_frames(cx, window);
}

/// The blocks in or near the Files preview's view, as the panel placed them.
fn near_keys(cx: &mut TestAppContext, files: &Entity<FilesPanel>, keys: &[String]) -> Vec<String> {
    cx.read(|cx| {
        let files = files.read(cx);
        let scroll = files.preview_scroll_for_test();
        let facts = files.diagrams_for_test().facts();
        keys.iter()
            .filter(|key| {
                chat_mermaid::is_near(
                    facts.placed(key),
                    -f32::from(scroll.offset().y),
                    f32::from(scroll.bounds().size.height),
                )
            })
            .cloned()
            .collect()
    })
}

/// A workspace Markdown file draws its sequence chart and flowchart inline with the chat's
/// card, from the frames the window asks for. Each toggles to source on its own and Copy writes
/// its exact body; an unsupported kind and an unclosed fence stay plain code; a chart the
/// renderer fails on shows its source and why.
#[gpui_kit::test]
fn files_markdown_diagram_blocks_draw_toggle_copy_and_fail_in_a_workspace_file(
    cx: &mut TestAppContext,
) {
    let base = inline_pages_for_test().1;
    let contents = format!(
        "# Flows\n\nThe handshake:\n\n{}\n\nThe release:\n\n{}\n\nNot drawn:\n\n{}\n\nStill typing:\n\n```mermaid\nsequenceDiagram\n    A->>B: hi\n",
        fence(SEQUENCE),
        fence(FLOW),
        fence(UNSUPPORTED)
    );
    let (window, _app, files) = open_file(cx, "docs/flows.md", &contents);
    let keys = keys(cx, &files);
    assert_eq!(keys.len(), 2, "two drawn blocks: {keys:?}");
    assert_eq!(keys[0], diagram_key(&block_of(&keys[0]), SEQUENCE));
    assert_eq!(keys[1], diagram_key(&block_of(&keys[1]), FLOW));
    assert!(keys[0].starts_with("file-preview-docs/flows.md-b"));
    // Both pages came from requested frames alone: no forced redraw drew them.
    assert_eq!(held(base), 2, "a page for each drawn block");
    assert!(has_page(cx, window, &keys[0]) && has_page(cx, window, &keys[1]));
    let (seq, flow) = (block_of(&keys[0]), block_of(&keys[1]));

    assert_eq!(count(cx, window, "Mermaid diagram"), 2);
    assert_eq!(count(cx, window, "Open diagram viewer"), 2);
    for block in [&seq, &flow] {
        assert!(exists(cx, window, &format!("diagram-source-{block}")));
        assert!(exists(cx, window, &format!("diagram-expand-{block}")));
        assert!(!exists(cx, window, &format!("diagram-preview-{block}")));
    }
    assert_eq!(
        count(cx, window, "Code block (mermaid)"),
        2,
        "the class diagram and the unclosed fence"
    );

    // Copy on the flowchart gives its body as written.
    click_id(cx, window, &format!("copy-{flow}"));
    assert_eq!(clipboard(cx).as_deref(), Some(FLOW));

    // The sequence chart shows its source; the flowchart stays drawn.
    click_id(cx, window, &format!("diagram-source-{seq}"));
    assert!(exists(cx, window, &format!("diagram-preview-{seq}")));
    assert!(!exists(cx, window, &format!("diagram-source-{seq}")));
    assert!(exists(cx, window, &format!("diagram-source-{flow}")));
    assert!(!has_page(cx, window, &keys[0]) && has_page(cx, window, &keys[1]));
    assert_eq!(count(cx, window, "Mermaid diagram"), 1);
    assert_eq!(count(cx, window, "Code block (mermaid)"), 3);
    assert_eq!(held(base), 1, "the source view released its page");
    click_id(cx, window, &format!("copy-{seq}"));
    assert_eq!(clipboard(cx).as_deref(), Some(SEQUENCE));
    click_id(cx, window, &format!("diagram-preview-{seq}"));
    assert_eq!(count(cx, window, "Mermaid diagram"), 2);
    assert_eq!(held(base), 2);
    assert_eq!(sizes(cx, &files).0, 0, "no block left in source");

    // The renderer fails on the flowchart: it shows its source and why, and copies exactly.
    report(
        cx,
        &files,
        &keys[1],
        PageMessage::Failed("Parse error on line 3: expected a node.".into()),
    );
    requested_frames(cx, window);
    assert_eq!(count(cx, window, "Mermaid diagram"), 1);
    assert_eq!(
        count(
            cx,
            window,
            "Couldn't draw this diagram. Parse error on line 3: expected a node."
        ),
        1
    );
    assert!(!exists(cx, window, &format!("diagram-source-{flow}")));
    assert!(exists(cx, window, &format!("diagram-source-{seq}")));
    assert_eq!(held(base), 1);
    click_id(cx, window, &format!("copy-{flow}"));
    assert_eq!(clipboard(cx).as_deref(), Some(FLOW));
}

/// Changed content and another file start clean: no old toggle, height, failure or page.
#[gpui_kit::test]
fn files_markdown_diagram_state_starts_clean_for_changed_content_and_another_file(
    cx: &mut TestAppContext,
) {
    let base = inline_pages_for_test().1;
    let contents = format!("# Flows\n\n{}\n\n{}\n", fence(SEQUENCE), fence(FLOW));
    let (window, _app, files) = open_file(cx, "docs/flows.md", &contents);
    let keys = keys(cx, &files);
    assert_eq!(keys.len(), 2);
    report(cx, &files, &keys[0], PageMessage::Height(200.0));
    report(cx, &files, &keys[1], PageMessage::Failed("No.".into()));
    cx.update(|cx| {
        files.update(cx, |files, cx| {
            files.toggle_diagram_source(keys[0].clone(), cx);
        });
    });
    requested_frames(cx, window);
    assert_eq!(sizes(cx, &files), (1, 1, 1));
    assert_eq!(count(cx, window, "Mermaid diagram"), 0);
    assert_eq!(held(base), 0);

    // The file changes on disk: both blocks draw again, from fresh pages at the default height.
    let made = inline_pages_for_test().0;
    show_file(
        cx,
        window,
        &files,
        "docs/flows.md",
        &format!("{contents}\nOne more line.\n"),
    );
    assert_eq!(sizes(cx, &files), (0, 0, 0));
    assert_eq!(held(base), 2);
    assert_eq!(inline_pages_for_test().0, made + 2, "new pages");
    assert_eq!(count(cx, window, "Mermaid diagram"), 2);
    assert!(!exists(
        cx,
        window,
        &format!("diagram-preview-{}", block_of(&keys[0]))
    ));
    let chart = find(cx, window, &format!("diagram-open-{}", block_of(&keys[0])))
        .expect("the chart is drawn");
    assert_eq!(
        f32::from(chart.size.height),
        chat_mermaid::INLINE_DEFAULT_HEIGHT_PX
    );

    // Another file: only its own block, nothing carried over.
    report(cx, &files, &keys[0], PageMessage::Height(220.0));
    show_file(cx, window, &files, "docs/other.md", &fence(SEQUENCE));
    assert_eq!(sizes(cx, &files), (0, 0, 0));
    let other = self::keys(cx, &files);
    assert_eq!(other.len(), 1);
    assert!(other[0].starts_with("file-preview-docs/other.md-b"));
    assert_eq!(count(cx, window, "Mermaid diagram"), 1);
    assert_eq!(held(base), 1);
}

/// Hub as these tests see it: Orbit document 408, two charts around an inline picture, and
/// document 409, which opens with a chart.
struct ScriptedHub;

impl ScriptedHub {
    fn body(entry: u64) -> Option<String> {
        match entry {
            408 => Some(format!(
                "# Automatic provider updates\n\n{}\n\n![Shot](orbit://document/orbit/9)\n\n{}\n",
                fence(FLOW),
                fence(SEQUENCE)
            )),
            409 => Some(format!(
                "{}\n\n![Shot](orbit://document/orbit/9)\n",
                fence(FLOW)
            )),
            _ => None,
        }
    }
}

fn tiny_png() -> Vec<u8> {
    let picture = image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 120, 200, 255]));
    let mut out = std::io::Cursor::new(Vec::new());
    picture
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("encodes");
    out.into_inner()
}

impl conn_panel_files::OrbitDocumentSource for ScriptedHub {
    fn load(
        &self,
        document: conn_state::OrbitDocumentRef,
    ) -> conn_panel_files::LocalFuture<Result<conn_panel_files::OrbitDocumentView, String>> {
        use conn_panel_files::{OrbitDocumentContent, OrbitDocumentView};
        let answer = match Self::body(document.entry()) {
            Some(body) => Ok(OrbitDocumentView {
                name: "automatic-provider-updates.md".into(),
                path: "Plans/automatic-provider-updates.md".into(),
                revision: 3,
                media_type: "text/markdown".into(),
                content: OrbitDocumentContent::Text(body),
            }),
            None => Err("This Orbit document does not exist.".into()),
        };
        Box::pin(async move { answer })
    }

    fn load_image(
        &self,
        _url: String,
    ) -> conn_panel_files::LocalFuture<Result<(&'static str, Vec<u8>), String>> {
        Box::pin(async { Ok(("image/png", tiny_png())) })
    }
}

/// Opens Orbit document `entry` from the scripted Hub, rendered.
fn open_orbit_document(
    cx: &mut TestAppContext,
    entry: u64,
) -> (AnyWindowHandle, Entity<ConnMacApp>, Entity<FilesPanel>) {
    let (window, app) = mount_app(cx);
    let files = files_of(cx, &app);
    cx.update(|cx| {
        files.update(cx, |files, _| {
            files.set_orbit_document_source(Rc::new(ScriptedHub));
        });
    });
    assert!(cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.handle_deep_link(&format!("orbit://document/orbit/{entry}"), cx)
        })
    }));
    requested_frames(cx, window);
    cx.update(|cx| files.update(cx, |files, cx| files.set_render_preview_for_test(true, cx)));
    requested_frames(cx, window);
    (window, app, files)
}

/// An Orbit document split around an inline picture draws both charts with the chat's card,
/// toggles each on its own and opens the viewer on the one asked for.
#[gpui_kit::test]
fn files_markdown_diagram_blocks_draw_in_an_orbit_document_with_an_inline_picture(
    cx: &mut TestAppContext,
) {
    let base = inline_pages_for_test().1;
    let (window, app, files) = open_orbit_document(cx, 408);
    assert_eq!(
        count(cx, window, "Preview Shot"),
        1,
        "the picture in between"
    );
    let keys = keys(cx, &files);
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert_eq!(keys[0], diagram_key(&block_of(&keys[0]), FLOW));
    assert_eq!(keys[1], diagram_key(&block_of(&keys[1]), SEQUENCE));
    let (flow, seq) = (block_of(&keys[0]), block_of(&keys[1]));
    assert_ne!(
        flow.rsplit_once("-b").map(|(segment, _)| segment),
        seq.rsplit_once("-b").map(|(segment, _)| segment),
        "the charts sit in the Markdown on either side of the picture"
    );
    assert_eq!(held(base), 2);
    assert_eq!(count(cx, window, "Mermaid diagram"), 2);

    // The second chart shows its source; the first stays drawn.
    click_id(cx, window, &format!("diagram-source-{seq}"));
    assert!(exists(cx, window, &format!("diagram-preview-{seq}")));
    assert!(exists(cx, window, &format!("diagram-source-{flow}")));
    assert!(has_page(cx, window, &keys[0]) && !has_page(cx, window, &keys[1]));
    assert_eq!(held(base), 1);
    click_id(cx, window, &format!("copy-{seq}"));
    assert_eq!(clipboard(cx).as_deref(), Some(SEQUENCE));

    // Expand on the first opens the viewer on it.
    click_id(cx, window, &format!("diagram-expand-{flow}"));
    let viewer = cx
        .read(|cx| app.read(cx).diagram_viewer_for_test())
        .expect("Expand opens the viewer");
    cx.read(|cx| {
        let block = viewer.read(cx).block();
        assert_eq!(block.key, keys[0]);
        assert_eq!(block.source, FLOW);
    });
    click_nth(cx, window, "Close diagram", 0);
    requested_frames(cx, window);
    assert!(has_page(cx, window, &keys[0]));
    assert_eq!(held(base), 1);
}

/// Pointer clicks on the buttons of a card that opens the document reach the card, not the
/// file's floating controls: Copy copies the chart, Expand opens the viewer on it and Show
/// source shows its source while the file stays rendered.
fn first_block_card_stays_clear_of_the_file_controls(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    files: &Entity<FilesPanel>,
) {
    let keys = keys(cx, files);
    assert_eq!(keys.len(), 1, "{keys:?}");
    let block = block_of(&keys[0]);
    let controls = find(cx, window, "files-file-controls").expect("file controls");
    let card = find(cx, window, &format!("md-{block}-diagram")).expect("the card");
    assert!(
        controls.bottom() <= card.top(),
        "the controls {controls:?} sit above the card {card:?}"
    );

    click_id(cx, window, &format!("copy-{block}"));
    assert_eq!(clipboard(cx).as_deref(), Some(FLOW), "the chart's body");

    click_id(cx, window, &format!("diagram-expand-{block}"));
    let viewer = cx
        .read(|cx| app.read(cx).diagram_viewer_for_test())
        .expect("Expand opens the viewer");
    assert_eq!(cx.read(|cx| viewer.read(cx).block().key.clone()), keys[0]);
    click_nth(cx, window, "Close diagram", 0);
    requested_frames(cx, window);

    click_id(cx, window, &format!("diagram-source-{block}"));
    assert!(
        exists(cx, window, &format!("diagram-preview-{block}")),
        "the chart shows its source"
    );
    assert!(
        cx.read(|cx| files.read(cx).renders_preview_for_test()),
        "the file stays rendered"
    );
}

/// A workspace Markdown file that opens with a chart keeps the card clear of the file controls.
#[gpui_kit::test]
fn files_markdown_diagram_first_block_of_a_workspace_file_stays_clear_of_the_controls(
    cx: &mut TestAppContext,
) {
    let (window, app, files) = open_file(cx, "docs/only-a-chart.md", &format!("{}\n", fence(FLOW)));
    first_block_card_stays_clear_of_the_file_controls(cx, window, &app, &files);
}

/// An Orbit document that opens with a chart keeps the card clear of the file controls.
#[gpui_kit::test]
fn files_markdown_diagram_first_block_of_an_orbit_document_stays_clear_of_the_controls(
    cx: &mut TestAppContext,
) {
    let (window, app, files) = open_orbit_document(cx, 409);
    first_block_card_stays_clear_of_the_file_controls(cx, window, &app, &files);
}

/// The chart, Expand and the keyboard open the viewer on a Files block. Its inline page goes
/// while the viewer shows it, at the same height; Escape and Close bring the block back where
/// it was, with the keyboard on it and the document at the same scroll.
#[gpui_kit::test]
fn files_markdown_diagram_opens_the_viewer_and_closing_restores_the_block(cx: &mut TestAppContext) {
    let base = inline_pages_for_test().1;
    let filler = |from: usize| {
        (from..from + 30)
            .map(|index| format!("Paragraph {index}.\n\n"))
            .collect::<String>()
    };
    let contents = format!("# Long\n\n{}{}\n\n{}", filler(0), fence(FLOW), filler(30));
    let (window, app, files) = open_file(cx, "docs/long.md", &contents);
    let keys = keys(cx, &files);
    assert_eq!(keys.len(), 1);
    let key = keys[0].clone();
    let block_id = block_of(&key);
    report(cx, &files, &key, PageMessage::Height(300.0));
    // Bring the block into the middle of the view.
    let top = cx.read(|cx| {
        files
            .read(cx)
            .diagrams_for_test()
            .facts()
            .placed(&key)
            .expect("placed")
            .0
    });
    scroll_to(cx, window, &files, (top - 200.0).max(0.0));
    let scroll = cx.read(|cx| files.read(cx).preview_scroll_for_test().offset());
    assert!(scroll.y < px(0.0), "the document scrolled: {scroll:?}");
    let block = all_labelled(cx, window, "Mermaid diagram")[0];
    assert!(has_page(cx, window, &key));

    for (opener, closer) in [
        ("diagram-open", "escape"),
        ("diagram-expand", "close"),
        ("diagram-open", "close"),
    ] {
        click_id(cx, window, &format!("{opener}-{block_id}"));
        let viewer = cx
            .read(|cx| app.read(cx).diagram_viewer_for_test())
            .unwrap_or_else(|| panic!("{opener} opens the viewer"));
        assert_eq!(cx.read(|cx| viewer.read(cx).block().key.clone()), key);
        assert_eq!(
            cx.read(|cx| files.read(cx).diagrams_for_test().expanded()),
            Some(key.clone())
        );
        assert_eq!(count(cx, window, "Diagram viewer"), 1);
        assert!(
            !has_page(cx, window, &key),
            "{opener}: inline page released"
        );
        assert_eq!(held(base), 0, "{opener}: no inline page held");
        assert_eq!(count(cx, window, "Showing in the diagram viewer"), 1);
        assert_eq!(
            all_labelled(cx, window, "Mermaid diagram")[0],
            block,
            "the block keeps its place and size"
        );
        match closer {
            "escape" => {
                cx.update_window(window, |_, window, cx| {
                    window.key_down("escape", false, cx);
                })
                .expect("mounted window");
                cx.run_until_parked();
            }
            _ => click_nth(cx, window, "Close diagram", 0),
        }
        requested_frames(cx, window);
        assert!(
            cx.read(|cx| app.read(cx).diagram_viewer_for_test())
                .is_none()
        );
        assert_eq!(
            cx.read(|cx| files.read(cx).diagrams_for_test().expanded()),
            None
        );
        assert!(has_page(cx, window, &key), "{closer}: drawn inline again");
        assert_eq!(held(base), 1);
        assert_eq!(
            cx.read(|cx| files.read(cx).preview_scroll_for_test().offset()),
            scroll,
            "{closer}: the document did not move"
        );
        assert_eq!(all_labelled(cx, window, "Mermaid diagram")[0], block);
        // The keyboard is back on the block: Enter opens it again.
        if closer == "escape" {
            cx.update_window(window, |_, window, cx| {
                window.key_down("enter", false, cx);
            })
            .expect("mounted window");
            cx.run_until_parked();
            assert!(
                cx.read(|cx| app.read(cx).diagram_viewer_for_test())
                    .is_some(),
                "Enter on the focused block opens it"
            );
            click_nth(cx, window, "Close diagram", 0);
            requested_frames(cx, window);
        }
    }
}

/// A long document of many charts: only blocks in or near the view hold a page. Scrolling away
/// and back releases and draws them again at the height they reported, without the document
/// moving. A theme change draws the held ones again; the source view, another file and a closed
/// panel release them all.
#[gpui_kit::test]
fn files_markdown_diagram_pages_live_only_near_the_view(cx: &mut TestAppContext) {
    let base = inline_pages_for_test().1;
    let body =
        |index: usize| format!("sequenceDiagram\n    participant A\n    A->>A: step {index}");
    let contents: String = (0..30)
        .map(|index| format!("## Step {index}\n\n{}\n\n", fence(&body(index))))
        .collect();
    let (window, app, files) = open_file(cx, "docs/steps.md", &contents);
    let keys = keys(cx, &files);
    assert_eq!(keys.len(), 30, "every block laid out");
    for (index, key) in keys.iter().enumerate() {
        assert_eq!(*key, diagram_key(&block_of(key), &body(index)));
        report(cx, &files, key, PageMessage::Height(150.0 + index as f32));
    }
    requested_frames(cx, window);
    let pages_match = |cx: &mut TestAppContext, at: &str| {
        let near = near_keys(cx, &files, &keys);
        assert!(
            !near.is_empty() && near.len() < keys.len(),
            "{at}: only some blocks are near: {}",
            near.len()
        );
        assert_eq!(
            held(base),
            near.len(),
            "{at}: a page for each near block only"
        );
        for key in &near {
            let visible = cx.read(|cx| {
                let files = files.read(cx);
                let scroll = files.preview_scroll_for_test();
                let (top, height) = files
                    .diagrams_for_test()
                    .facts()
                    .placed(key)
                    .expect("placed");
                let view_top = -f32::from(scroll.offset().y);
                top < view_top + f32::from(scroll.bounds().size.height) && top + height > view_top
            });
            if visible {
                assert!(
                    has_page(cx, window, key),
                    "{at}: {key} in view has its page"
                );
            }
        }
        near
    };
    let placed = |cx: &mut TestAppContext, key: &str| {
        cx.read(|cx| files.read(cx).diagrams_for_test().facts().placed(key))
            .expect("placed")
    };
    let first_near = pages_match(cx, "top");
    assert!(first_near.contains(&keys[0]));
    let first = placed(cx, &keys[0]);
    let last = placed(cx, &keys[29]);
    assert_eq!(first.1 as u32, 150, "the first chart's reported height");

    // To the end: the first blocks release their pages and keep their heights.
    scroll_to(cx, window, &files, 1_000_000.0);
    let bottom_near = pages_match(cx, "bottom");
    assert!(!bottom_near.contains(&keys[0]) && bottom_near.contains(&keys[29]));
    assert!(!has_page(cx, window, &keys[0]));
    assert_eq!(
        placed(cx, &keys[0]),
        first,
        "a released block keeps its height"
    );
    assert_eq!(placed(cx, &keys[29]), last, "the document did not jump");

    // Back to the top: drawn again from new pages, at the same height and place.
    let made = inline_pages_for_test().0;
    scroll_to(cx, window, &files, 0.0);
    assert_eq!(pages_match(cx, "top again"), first_near);
    assert!(has_page(cx, window, &keys[0]));
    assert!(
        inline_pages_for_test().0 > made,
        "the pages were made again"
    );
    assert_eq!(placed(cx, &keys[0]), first);
    assert_eq!(placed(cx, &keys[29]), last);
    let chart = find(cx, window, &format!("diagram-open-{}", block_of(&keys[0])))
        .expect("the chart is drawn");
    assert_eq!(f32::from(chart.size.height), 150.0);

    // A theme change draws every held page again.
    let (made, held_now) = inline_pages_for_test();
    let light = conn_theme::Tokens::derive(
        &conn_theme::theme_by_id("conn-light").expect("built-in light theme"),
    );
    cx.update(|cx| app.update(cx, |app, cx| app.set_tokens(light, cx)));
    requested_frames(cx, window);
    assert_eq!(
        inline_pages_for_test(),
        (made + (held_now - base), held_now)
    );

    // One block's source view releases its page.
    cx.update(|cx| {
        files.update(cx, |files, cx| {
            files.toggle_diagram_source(keys[0].clone(), cx);
        });
    });
    requested_frames(cx, window);
    assert!(!has_page(cx, window, &keys[0]));
    assert_eq!(held(base), held_now - base - 1);
    cx.update(|cx| {
        files.update(cx, |files, cx| {
            files.toggle_diagram_source(keys[0].clone(), cx);
        });
    });
    requested_frames(cx, window);

    // The file's source view releases them all, and the rendered view draws them again.
    cx.update(|cx| files.update(cx, |files, cx| files.set_render_preview_for_test(false, cx)));
    requested_frames(cx, window);
    assert_eq!(held(base), 0, "source view");
    cx.update(|cx| files.update(cx, |files, cx| files.set_render_preview_for_test(true, cx)));
    requested_frames(cx, window);
    assert!(held(base) > 0);

    // Another file releases them all.
    show_file(cx, window, &files, "docs/plain.md", "# Nothing drawn\n");
    assert_eq!(held(base), 0, "another file");
    show_file(cx, window, &files, "docs/steps.md", &contents);
    assert!(held(base) > 0);

    // A closed panel releases them all.
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    requested_frames(cx, window);
    assert!(!cx.read(|cx| app.read(cx).layout().right_panel_open));
    assert_eq!(held(base), 0, "closed panel");
}
