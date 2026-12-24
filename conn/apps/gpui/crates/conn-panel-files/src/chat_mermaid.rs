//! Mermaid fences in rendered Markdown: chat messages and the Files panel's Markdown preview.
//! Both draw them with the Files panel's page: the same shared sequence and flowchart renderer,
//! dot-grid canvas, CSP and escaping. Inline the page only shows the chart and reports the
//! height that shows it whole. Expanded it pans, zooms and fits like the Files preview.
//!
//! [`Diagrams`] holds what a host learns about the blocks it shows, keyed by each block's
//! diagram key (its place and body), so two blocks change on their own and an edited body
//! starts over.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use conn_theme::Tokens;
use serde_json::Value;

pub use crate::mermaid::Command;
use crate::mermaid::{self, Chart, Framing};

/// Space the inline preview keeps around its chart.
pub const INLINE_INSET_PX: f32 = 12.0;
/// Space the expanded canvas keeps around its chart when it fits it.
const EXPANDED_INSET_PX: f32 = 16.0;
/// Longest error text kept from a page message.
const MAX_ERROR_CHARS: usize = 300;
/// The inline chart's height before its page reports one.
pub const INLINE_DEFAULT_HEIGHT_PX: f32 = 280.0;
/// The inline chart's height stays within these; a taller chart is scaled down to fit.
pub const INLINE_MIN_HEIGHT_PX: f32 = 120.0;
pub const INLINE_MAX_HEIGHT_PX: f32 = 480.0;

/// What a host learns about the diagram blocks of the Markdown it shows.
#[derive(Debug, Default)]
pub struct Diagrams {
    /// Blocks the reader switched to source.
    pub source_keys: HashSet<String>,
    /// Shared with the render hooks, which outlive the borrow of the host.
    facts: DiagramFacts,
    /// Bumped by [`Self::clear`], so a host scopes its pages by it and none outlives a clear.
    generation: u64,
}

/// The heights, failures, places and the viewer's block, as the render hooks read them.
#[derive(Clone, Debug, Default)]
pub struct DiagramFacts(Rc<RefCell<Facts>>);

#[derive(Debug, Default)]
struct Facts {
    heights: HashMap<String, f32>,
    failed: HashMap<String, String>,
    /// Where each block last laid out in a scrolled document: its top and height there.
    placed: HashMap<String, (f32, f32)>,
    /// The block the diagram viewer shows.
    expanded: Option<String>,
}

impl Diagrams {
    /// The facts, for the render hooks.
    pub fn facts(&self) -> DiagramFacts {
        self.facts.clone()
    }

    /// Forgets every block: other content shows. Pages scoped by [`Self::generation`] go too,
    /// so none reports into the new content.
    pub fn clear(&mut self) {
        self.source_keys.clear();
        *self.facts.0.borrow_mut() = Facts::default();
        self.generation = self.generation.wrapping_add(1);
    }

    /// Changes with every [`Self::clear`].
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Switches block `key` between its chart and its source.
    pub fn toggle_source(&mut self, key: String) {
        if !self.source_keys.remove(&key) {
            self.source_keys.insert(key);
        }
    }

    /// Takes what block `key`'s inline page reports. Returns whether the block changed: a new
    /// height (kept within the inline bounds) or a failure.
    pub fn take_message(&self, key: &str, message: PageMessage) -> bool {
        let mut facts = self.facts.0.borrow_mut();
        match message {
            PageMessage::Height(height) => {
                let height = height
                    .clamp(INLINE_MIN_HEIGHT_PX, INLINE_MAX_HEIGHT_PX)
                    .round();
                facts.heights.insert(key.to_owned(), height) != Some(height)
            }
            PageMessage::Failed(why) => {
                facts.failed.insert(key.to_owned(), why.clone()) != Some(why)
            }
            PageMessage::Zoom(_) => false,
        }
    }

    /// The diagram viewer shows block `key`.
    pub fn expand(&self, key: String) {
        self.facts.0.borrow_mut().expanded = Some(key);
    }

    /// The diagram viewer closed. Returns whether it showed one of these blocks.
    pub fn viewer_closed(&self) -> bool {
        self.facts.0.borrow_mut().expanded.take().is_some()
    }

    /// The block the diagram viewer shows.
    pub fn expanded(&self) -> Option<String> {
        self.facts.0.borrow().expanded.clone()
    }

    /// The height block `key`'s chart takes, once its page reported one.
    pub fn height(&self, key: &str) -> Option<f32> {
        self.facts.0.borrow().heights.get(key).copied()
    }

    /// The blocks that laid out in a scrolled document, top to bottom.
    pub fn placed_keys(&self) -> Vec<String> {
        let facts = self.facts.0.borrow();
        let mut placed: Vec<_> = facts.placed.iter().collect();
        placed.sort_by(|a, b| a.1.0.total_cmp(&b.1.0));
        placed.into_iter().map(|(key, _)| key.clone()).collect()
    }

    /// How many blocks show source, have a height and failed.
    pub fn sizes(&self) -> (usize, usize, usize) {
        let facts = self.facts.0.borrow();
        (
            self.source_keys.len(),
            facts.heights.len(),
            facts.failed.len(),
        )
    }
}

impl DiagramFacts {
    /// The height block `key`'s chart takes inline.
    pub fn height(&self, key: &str) -> f32 {
        self.0
            .borrow()
            .heights
            .get(key)
            .copied()
            .unwrap_or(INLINE_DEFAULT_HEIGHT_PX)
    }

    /// Why the renderer could not draw block `key`.
    pub fn failed(&self, key: &str) -> Option<String> {
        self.0.borrow().failed.get(key).cloned()
    }

    /// Whether the diagram viewer shows block `key`.
    pub fn is_expanded(&self, key: &str) -> bool {
        self.0.borrow().expanded.as_deref() == Some(key)
    }

    /// Where block `key` last laid out in its scrolled document.
    pub fn placed(&self, key: &str) -> Option<(f32, f32)> {
        self.0.borrow().placed.get(key).copied()
    }

    /// Block `key` laid out at `top` in its scrolled document, `height` tall.
    pub fn place(&self, key: &str, top: f32, height: f32) {
        self.0
            .borrow_mut()
            .placed
            .insert(key.to_owned(), (top, height));
    }
}

/// Whether a block placed at `placed` (its top and height in a scrolled document) is in view or
/// within one view of it, with the view's top at `scroll_top` and `viewport` tall. A block
/// that has not laid out yet, or a view that has no size yet, is not near.
pub fn is_near(placed: Option<(f32, f32)>, scroll_top: f32, viewport: f32) -> bool {
    let Some((top, height)) = placed else {
        return false;
    };
    viewport > 0.0 && top < scroll_top + 2.0 * viewport && top + height > scroll_top - viewport
}

/// Whether the installed renderer draws this kind of chart: a Mermaid `sequenceDiagram` or
/// flowchart, as the Files panel previews. Any other kind stays source.
pub fn is_supported(source: &str) -> bool {
    mermaid::DiagramKind::detect(source).is_some()
}

/// Where the chat shows a chart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// In its message: a still preview the chat scrolls over.
    Inline,
    /// In the diagram viewer: pan, zoom, pinch and Fit.
    Expanded,
}

/// The isolated page that draws `source` for `placement`. `prefix` is the surface's console
/// prefix and nonce ([`conn_panel_browser::isolated_surface::IsolatedSurface::new`]).
pub fn page(source: &str, tokens: &Tokens, prefix: &str, placement: Placement) -> String {
    let chart = Chart::read("chat/diagram.mmd", source);
    let framing = match placement {
        Placement::Inline => Framing {
            inset_top: INLINE_INSET_PX,
            inset_edge: INLINE_INSET_PX,
            interactive: false,
            report_height: true,
        },
        Placement::Expanded => Framing {
            inset_top: EXPANDED_INSET_PX,
            inset_edge: EXPANDED_INSET_PX,
            interactive: true,
            report_height: false,
        },
    };
    mermaid::page_with(&chart, source, tokens, prefix, framing)
}

/// What a chat diagram page reports.
#[derive(Clone, Debug, PartialEq)]
pub enum PageMessage {
    /// The canvas's zoom level, in whole percent.
    Zoom(u16),
    /// The height in pixels that shows the chart whole at the page's width.
    Height(f32),
    /// The renderer could not draw the chart: why.
    Failed(String),
}

/// Reads one page message. Messages are untrusted.
pub fn read_message(message: &Value) -> Option<PageMessage> {
    if let Some(zoom) = mermaid::zoom_percent(message) {
        return Some(PageMessage::Zoom(zoom));
    }
    if let Some(height) = message.get("height") {
        return height
            .as_f64()
            .filter(|height| height.is_finite() && (1.0..=100_000.0).contains(height))
            .map(|height| PageMessage::Height(height as f32));
    }
    let error = message.get("error")?.as_str()?;
    let error: String = error
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_ERROR_CHARS)
        .collect();
    Some(PageMessage::Failed(if error.is_empty() {
        "The diagram could not be drawn.".to_owned()
    } else {
        error
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tokens() -> Tokens {
        Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("built-in theme"))
    }

    const SEQUENCE: &str = "sequenceDiagram
    participant C as Conn Client
    participant S as Conn Server
    C->>S: Subscribe(threadId, cursor)
    loop Token Stream
        S-->>C: Frame(coalescedDelta)
    end
";

    #[test]
    fn mermaid_sequence_charts_and_flowcharts_are_the_supported_kinds() {
        assert!(is_supported(SEQUENCE));
        assert!(is_supported("%% kind: x\n\n  sequenceDiagram  \nA->>B: hi"));
        for source in [
            "flowchart TD\nA-->B",
            "graph LR\nA-->B",
            "graph\nA-->B",
            "graph LR; A-->B",
            "%%{init: {\"flowchart\": {\"curve\": \"basis\"}}}%%\nflowchart LR\nA-->B",
            "---\ntitle: Deploy\n---\nflowchart TB\nA-->B",
            "\r\n  flowchart TD\r\nA-->B",
        ] {
            assert!(is_supported(source), "{source:?}");
        }
        for source in [
            "classDiagram\nA <|-- B",
            "stateDiagram-v2\n[*] --> A",
            "erDiagram\nA ||--o{ B : has",
            "gantt\ntitle x",
            "pie\n\"a\": 1",
            "flowchart-elk TD\nA-->B",
            "flowcharts\nA-->B",
            "graphs LR",
            // The sequence renderer reads no front matter.
            "---\ntitle: x\n---\nsequenceDiagram",
            // Front matter that never closes.
            "---\ntitle: x\nflowchart TD",
            "sequenceDiagram2",
            "",
            "%% only a comment",
        ] {
            assert!(!is_supported(source), "{source:?}");
        }
        // The chat gates on the very check the Files page draws with.
        assert_eq!(
            mermaid::DiagramKind::detect("graph TD\nA-->B"),
            Some(mermaid::DiagramKind::Flowchart)
        );
        assert_eq!(
            mermaid::DiagramKind::detect(SEQUENCE),
            Some(mermaid::DiagramKind::Sequence)
        );
    }

    #[test]
    fn mermaid_chat_pages_share_the_files_renderer_and_policy() {
        let tokens = tokens();
        let source = "sequenceDiagram\nparticipant A as </script><img src=x>\n";
        let inline = page(source, &tokens, "__CONN_DOC_n1__:", Placement::Inline);
        let expanded = page(source, &tokens, "__CONN_DOC_n1__:", Placement::Expanded);
        for page in [&inline, &expanded] {
            assert!(page.contains("default-src 'none'; script-src 'nonce-__CONN_DOC_n1__'"));
            assert!(page.contains(mermaid::RENDERER));
            assert!(page.contains(r"\u003c/script>\u003cimg src=x>"));
            assert_eq!(page.to_ascii_lowercase().matches("</script").count(), 2);
        }
        assert!(inline.contains(r#""interactive":false"#));
        assert!(inline.contains(r#""reportHeight":true"#));
        assert!(expanded.contains(r#""interactive":true"#));
        assert!(expanded.contains(r#""reportHeight":false"#));
        for page in [&inline, &expanded] {
            assert!(page.contains(r#""inset":{"#));
        }
        assert!(inline.contains(r#""top":12.0"#) && inline.contains(r#""edge":12.0"#));
        assert!(expanded.contains(r#""top":16.0"#) && expanded.contains(r#""edge":16.0"#));
        // A flowchart fence gets the same page, mounted as a flowchart.
        let flow = "flowchart TD\nA[\"</script>\"] --> B";
        for placement in [Placement::Inline, Placement::Expanded] {
            let page = page(flow, &tokens, "__CONN_DOC_n2__:", placement);
            assert!(page.contains("default-src 'none'; script-src 'nonce-__CONN_DOC_n2__'"));
            assert!(page.contains(mermaid::RENDERER));
            assert!(page.contains(r#""diagram":"flowchart""#));
            assert_eq!(page.to_ascii_lowercase().matches("</script").count(), 2);
        }
        assert!(
            page(source, &tokens, "__CONN_DOC_n1__:", Placement::Inline)
                .contains(r#""diagram":"sequence""#)
        );
    }

    #[test]
    fn mermaid_blocks_near_the_view_are_the_ones_with_a_page() {
        // A 600px view whose top is 2000px down the document.
        let near = |top: f32| is_near(Some((top, 300.0)), 2000.0, 600.0);
        assert!(near(2100.0), "in view");
        assert!(near(1200.0) && near(3100.0), "within a view of it");
        assert!(!near(1000.0), "a view and more above");
        assert!(!near(3200.0), "a view and more below");
        assert!(!is_near(None, 0.0, 600.0), "not laid out yet");
        assert!(!is_near(Some((0.0, 300.0)), 0.0, 0.0), "no view yet");
    }

    #[test]
    fn mermaid_block_facts_follow_their_keys_and_clear() {
        let mut diagrams = Diagrams::default();
        let facts = diagrams.facts();
        assert_eq!(facts.height("a"), INLINE_DEFAULT_HEIGHT_PX);
        assert!(diagrams.take_message("a", PageMessage::Height(5.0)));
        assert!(
            !diagrams.take_message("a", PageMessage::Height(5.0)),
            "unchanged"
        );
        assert_eq!(facts.height("a"), INLINE_MIN_HEIGHT_PX);
        assert!(diagrams.take_message("b", PageMessage::Height(9000.0)));
        assert_eq!(diagrams.height("b"), Some(INLINE_MAX_HEIGHT_PX));
        assert!(!diagrams.take_message("b", PageMessage::Zoom(80)));
        assert!(diagrams.take_message("b", PageMessage::Failed("why".into())));
        assert_eq!(facts.failed("b").as_deref(), Some("why"));
        diagrams.toggle_source("a".into());
        assert!(diagrams.source_keys.contains("a"));
        diagrams.expand("a".into());
        assert!(facts.is_expanded("a") && !facts.is_expanded("b"));
        facts.place("b", 400.0, 120.0);
        facts.place("a", 10.0, 120.0);
        assert_eq!(facts.placed("a"), Some((10.0, 120.0)));
        assert_eq!(diagrams.placed_keys(), ["a", "b"], "top to bottom");
        assert_eq!(diagrams.sizes(), (1, 2, 1));
        let generation = diagrams.generation();
        diagrams.clear();
        assert_eq!(diagrams.sizes(), (0, 0, 0));
        assert_ne!(diagrams.generation(), generation, "pages start over");
        assert_eq!(diagrams.expanded(), None);
        assert_eq!(facts.placed("a"), None, "the hooks' facts clear too");
        assert!(!diagrams.viewer_closed());
    }

    #[test]
    fn mermaid_page_messages_are_checked() {
        assert_eq!(
            read_message(&json!({"zoom": 80})),
            Some(PageMessage::Zoom(80))
        );
        assert_eq!(
            read_message(&json!({"height": 412})),
            Some(PageMessage::Height(412.0))
        );
        assert_eq!(
            read_message(&json!({"error": "Line 3:   Declare participant X."})),
            Some(PageMessage::Failed("Line 3: Declare participant X.".into()))
        );
        assert_eq!(
            read_message(&json!({"error": "   "})),
            Some(PageMessage::Failed(
                "The diagram could not be drawn.".into()
            ))
        );
        let long = read_message(&json!({"error": "x".repeat(2000)}));
        assert!(matches!(long, Some(PageMessage::Failed(why)) if why.len() == MAX_ERROR_CHARS));
        for junk in [
            json!({"height": -4}),
            json!({"height": "300"}),
            json!({"height": 1e9}),
            json!({"error": 4}),
            json!({"draftAt": [1, 2]}),
            json!([1]),
        ] {
            assert_eq!(read_message(&junk), None, "{junk}");
        }
    }
}
