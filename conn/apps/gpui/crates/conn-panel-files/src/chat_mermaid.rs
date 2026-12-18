//! Mermaid fences in the chat. The chat draws them with the Files panel's page: the same shared
//! sequence and flowchart renderer, dot-grid canvas, CSP and escaping. Inline the page only shows the chart and
//! reports the height that shows it whole. Expanded it pans, zooms and fits like the Files
//! preview.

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
