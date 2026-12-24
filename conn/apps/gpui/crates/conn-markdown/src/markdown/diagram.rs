//! Closed `mermaid` fences the host draws as diagrams.
//!
//! The Markdown crate keeps the card: its header, the source/preview toggle, Expand, Wrap and
//! Copy. The host draws the chart itself through [`DiagramOptions::mount`] and says through
//! [`DiagramOptions::status`] whether it can. A fence that is still open, a kind the host does
//! not draw, and a chart the host failed to draw all stay readable, copyable source.
//!
//! Each block's state is keyed by [`diagram_key`]: the message, the block's place in it and the
//! body, so two blocks toggle on their own and an edited body starts over.

use std::collections::HashSet;
use std::rc::Rc;

use conn_theme::Tokens;
use gpui_kit::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, Role, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use super::{
    CodeCardParts, MarkdownOptions, SyntaxSpan, md_ax_id, quick_hash, render_code_block,
    render_code_card,
};
use crate::card_face::{CARD_ACTION_BOX_PX, CARD_ACTION_ICON_PX, CARD_BODY_RADIUS_PX};
use crate::color::{hsla, hsla_alpha};
use crate::icons;
use conn_ui::a11y::ConnA11yExt as _;

pub(super) const SHOW_SOURCE_GLYPH: &str = "superhero/code.svg";
pub(super) const SHOW_PREVIEW_GLYPH: &str = "superhero/show.svg";
const EXPAND_GLYPH: &str = "superhero/maximize.svg";

/// A closed diagram fence: its state key, its block id and its body exactly as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagramBlock {
    pub key: String,
    pub block_id: String,
    pub source: String,
}

/// Whether the host draws a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagramStatus {
    /// Not a kind the host draws: a plain code block.
    Unsupported,
    /// The host tried and could not draw it: source, with why.
    Failed(String),
    /// The host draws it.
    Ready,
}

/// Says whether the host draws a block.
pub type DiagramStatusHook = Rc<dyn Fn(&DiagramBlock) -> DiagramStatus>;
/// The host's drawn chart for a block. It sets its own height.
pub type DiagramMountHook = Rc<dyn Fn(&DiagramBlock) -> AnyElement>;
/// Switches a block (by key) between its chart and its source.
pub type DiagramToggleCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;
/// Opens a block in the host's diagram viewer.
pub type DiagramExpandCallback = Rc<dyn Fn(DiagramBlock, &mut Window, &mut App)>;

/// How the host draws diagram fences ([`MarkdownOptions::diagrams`]).
#[derive(Clone)]
pub struct DiagramOptions<'a> {
    /// Keys of the blocks the reader switched to source.
    pub source_keys: &'a HashSet<String>,
    pub status: DiagramStatusHook,
    pub mount: DiagramMountHook,
    pub on_toggle_source: DiagramToggleCallback,
    pub on_expand: DiagramExpandCallback,
}

impl std::fmt::Debug for DiagramOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagramOptions")
            .field("source_keys", &self.source_keys)
            .finish_non_exhaustive()
    }
}

/// Whether a fence's language names a diagram the host may draw.
pub fn is_diagram_language(language: &str) -> bool {
    language.trim().eq_ignore_ascii_case("mermaid")
}

/// The key of a diagram block's state: its block id (message and place) and its body.
pub fn diagram_key(block_id: &str, source: &str) -> String {
    format!("{block_id}@{:016x}-{}", quick_hash(source), source.len())
}

/// The host's diagram options when this fence is a closed diagram fence, in a chat message or
/// a Files preview.
pub(super) fn diagram_fence<'o, 'a>(
    language: Option<&str>,
    open: bool,
    options: &'o MarkdownOptions<'a>,
) -> Option<&'o DiagramOptions<'a>> {
    if open || !language.is_some_and(is_diagram_language) {
        return None;
    }
    options.diagrams.as_ref()
}

pub(super) fn action_button(
    id: String,
    ax_id: SharedString,
    label: &'static str,
    glyph: &'static str,
    tokens: &Tokens,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let hover = hsla_alpha(tokens.foreground, 0.06);
    let button = div()
        .id(SharedString::from(id))
        .a11y_button(ax_id, label)
        .tab_index(0)
        .flex()
        .items_center()
        .justify_center()
        .size(px(CARD_ACTION_BOX_PX))
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
        .child(icons::icon(
            glyph,
            CARD_ACTION_ICON_PX,
            hsla(tokens.muted_foreground),
        ));
    #[cfg(any(test, feature = "test-support"))]
    let button = gpui_kit::TestSupportExt::test_support(button);
    button.into_any_element()
}

/// A closed diagram fence: the drawn chart, its source on request, or source when it cannot be
/// drawn.
pub(super) fn render_diagram_block(
    block_id: &str,
    language: &str,
    code: &str,
    highlights: &[SyntaxSpan],
    diagrams: &DiagramOptions<'_>,
    tokens: &Tokens,
    options: &MarkdownOptions<'_>,
) -> AnyElement {
    let block = DiagramBlock {
        key: diagram_key(block_id, code),
        block_id: block_id.to_owned(),
        source: code.to_owned(),
    };
    let language = Some(language);
    match (diagrams.status)(&block) {
        DiagramStatus::Unsupported => {
            render_code_block(block_id, language, code, highlights, tokens, options)
        }
        DiagramStatus::Failed(why) => render_code_card(
            block_id,
            language,
            code,
            highlights,
            tokens,
            options,
            CodeCardParts {
                note: Some(format!("Couldn't draw this diagram. {why}").into()),
                ..CodeCardParts::default()
            },
        ),
        DiagramStatus::Ready if diagrams.source_keys.contains(&block.key) => {
            let toggle = diagrams.on_toggle_source.clone();
            let key = block.key.clone();
            let show_preview = action_button(
                format!("diagram-preview-{block_id}"),
                md_ax_id(block_id, "diagram.preview"),
                "Show diagram",
                SHOW_PREVIEW_GLYPH,
                tokens,
                move |window, cx| toggle(key.clone(), window, cx),
            );
            render_code_card(
                block_id,
                language,
                code,
                highlights,
                tokens,
                options,
                CodeCardParts {
                    leading_actions: vec![show_preview],
                    ..CodeCardParts::default()
                },
            )
        }
        DiagramStatus::Ready => {
            let toggle = diagrams.on_toggle_source.clone();
            let key = block.key.clone();
            let show_source = action_button(
                format!("diagram-source-{block_id}"),
                md_ax_id(block_id, "diagram.source"),
                "Show source",
                SHOW_SOURCE_GLYPH,
                tokens,
                move |window, cx| toggle(key.clone(), window, cx),
            );
            let expand = diagrams.on_expand.clone();
            let expanded = block.clone();
            let expand = action_button(
                format!("diagram-expand-{block_id}"),
                md_ax_id(block_id, "diagram.expand"),
                "Expand diagram",
                EXPAND_GLYPH,
                tokens,
                move |window, cx| expand(expanded.clone(), window, cx),
            );
            let chart = div()
                .w_full()
                .min_w_0()
                .rounded(px(CARD_BODY_RADIUS_PX))
                .overflow_hidden()
                .child((diagrams.mount)(&block))
                .into_any_element();
            render_code_card(
                block_id,
                language,
                code,
                highlights,
                tokens,
                options,
                CodeCardParts {
                    leading_actions: vec![show_source, expand],
                    no_wrap_toggle: true,
                    title: None,
                    body: Some(chart),
                    note: None,
                    frame: Some(("diagram", Role::Figure, "Mermaid diagram".to_owned())),
                },
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::{MarkdownBlock, parse_markdown};

    #[test]
    fn diagram_keys_follow_the_block_and_its_body() {
        let a = diagram_key("m1-b0", "sequenceDiagram\nA->>B: hi");
        assert_eq!(a, diagram_key("m1-b0", "sequenceDiagram\nA->>B: hi"));
        assert_ne!(a, diagram_key("m1-b1", "sequenceDiagram\nA->>B: hi"));
        assert_ne!(a, diagram_key("m2-b0", "sequenceDiagram\nA->>B: hi"));
        assert_ne!(a, diagram_key("m1-b0", "sequenceDiagram\nA->>B: ho"));
        assert!(a.starts_with("m1-b0@"));
    }

    #[test]
    fn only_mermaid_fences_are_diagram_fences() {
        for language in ["mermaid", "Mermaid", " MERMAID "] {
            assert!(is_diagram_language(language), "{language}");
        }
        for language in ["mmd", "rust", "", "mermaid-js"] {
            assert!(!is_diagram_language(language), "{language}");
        }
    }

    /// A fence that is still streaming has no closing line: it is open until it does.
    #[test]
    fn a_diagram_fence_is_open_until_its_closing_line_arrives() {
        let body = "sequenceDiagram\n    A->>B: hi\n";
        let steps = [
            ("```mermaid\n", true),
            ("```mermaid\nsequenceDiagram\n    A->>B: h", true),
            ("```mermaid\nsequenceDiagram\n    A->>B: hi\n``", true),
            ("```mermaid\nsequenceDiagram\n    A->>B: hi\n```", false),
            (
                "```mermaid\nsequenceDiagram\n    A->>B: hi\n```\n\nAfter.",
                false,
            ),
        ];
        for (text, open) in steps {
            let blocks = parse_markdown(text);
            let Some(MarkdownBlock::CodeBlock {
                open: is_open,
                code,
                ..
            }) = blocks.first()
            else {
                panic!("a code block for {text:?}");
            };
            assert_eq!(*is_open, open, "{text:?}");
            if !open {
                assert_eq!(code.as_str(), body.trim_end_matches('\n'), "exact body");
            }
        }
    }
}
