//! Closed `diff` fences the host draws as Diff panel rows.
//!
//! The Markdown crate keeps the card: the source/preview toggle, Wrap and Copy, which copies the
//! body exactly as written in either view. The host says through [`DiffFenceOptions::eligible`]
//! whether it can draw a fence, and draws its header title and rows through
//! [`DiffFenceOptions::mount`]. A fence that is still open, one the host cannot read and any
//! other language stay a plain code block.
//!
//! Each block's state is keyed by [`diff_fence_key`]: the message, the block's place in it and
//! the body, so two blocks toggle on their own and an edited body starts over. Wrap is the code
//! block's own, keyed by the block id, and applies to both views.

use std::collections::HashSet;
use std::rc::Rc;

use conn_theme::Tokens;
use gpui_kit::{AnyElement, App, Role, Window};

use super::diagram::{SHOW_PREVIEW_GLYPH, SHOW_SOURCE_GLYPH, action_button};
use super::{
    CodeCardParts, MarkdownOptions, SyntaxSpan, md_ax_id, quick_hash, render_code_block,
    render_code_card,
};

/// A closed `diff` fence: its state key, its block id and its body exactly as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffFenceBlock {
    pub key: String,
    pub block_id: String,
    pub source: String,
}

/// What the host draws for a fence it can read.
pub struct DiffFencePreview {
    /// The card header's title, in place of the language name.
    pub title: AnyElement,
    /// The rows, in place of the code.
    pub body: AnyElement,
    /// The card's accessibility label.
    pub label: String,
}

impl std::fmt::Debug for DiffFencePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiffFencePreview")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

/// Whether the host can draw a fence's rows.
pub type DiffFenceEligibleHook = Rc<dyn Fn(&DiffFenceBlock) -> bool>;
/// The host's title and rows for a fence, wrapped or not.
pub type DiffFenceMountHook = Rc<dyn Fn(&DiffFenceBlock, bool) -> DiffFencePreview>;
/// Switches a block (by key) between its rows and its source.
pub type DiffFenceToggleCallback = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// How the host draws `diff` fences ([`MarkdownOptions::diff_fences`]).
#[derive(Clone)]
pub struct DiffFenceOptions<'a> {
    /// Keys of the blocks the reader switched to source.
    pub source_keys: &'a HashSet<String>,
    pub eligible: DiffFenceEligibleHook,
    pub mount: DiffFenceMountHook,
    pub on_toggle_source: DiffFenceToggleCallback,
}

impl std::fmt::Debug for DiffFenceOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiffFenceOptions")
            .field("source_keys", &self.source_keys)
            .finish_non_exhaustive()
    }
}

/// Whether a fence's language (its info string's first word) is `diff`. `patch` and `udiff`
/// stay code.
pub fn is_diff_language(language: &str) -> bool {
    language.trim().eq_ignore_ascii_case("diff")
}

/// The key of a diff block's state: its block id (message and place) and its body.
pub fn diff_fence_key(block_id: &str, source: &str) -> String {
    format!("{block_id}@{:016x}-{}", quick_hash(source), source.len())
}

/// The host's diff options when this fence is a closed `diff` fence in the chat.
pub(super) fn diff_fence<'o, 'a>(
    language: Option<&str>,
    open: bool,
    options: &'o MarkdownOptions<'a>,
) -> Option<&'o DiffFenceOptions<'a>> {
    if open || options.is_files() || !language.is_some_and(is_diff_language) {
        return None;
    }
    options.diff_fences.as_ref()
}

/// A closed `diff` fence: its rows, its source on request, or source when the host cannot read
/// it.
pub(super) fn render_diff_fence_block(
    block_id: &str,
    language: &str,
    code: &str,
    highlights: &[SyntaxSpan],
    diffs: &DiffFenceOptions<'_>,
    tokens: &Tokens,
    options: &MarkdownOptions<'_>,
) -> AnyElement {
    let block = DiffFenceBlock {
        key: diff_fence_key(block_id, code),
        block_id: block_id.to_owned(),
        source: code.to_owned(),
    };
    let language = Some(language);
    if !(diffs.eligible)(&block) {
        return render_code_block(block_id, language, code, highlights, tokens, options);
    }
    let toggle = diffs.on_toggle_source.clone();
    let key = block.key.clone();
    let on_toggle = move |window: &mut Window, cx: &mut App| toggle(key.clone(), window, cx);
    if diffs.source_keys.contains(&block.key) {
        let show_preview = action_button(
            format!("diff-preview-{block_id}"),
            md_ax_id(block_id, "diff.preview"),
            "Show diff preview",
            SHOW_PREVIEW_GLYPH,
            tokens,
            on_toggle,
        );
        return render_code_card(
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
        );
    }
    let show_source = action_button(
        format!("diff-source-{block_id}"),
        md_ax_id(block_id, "diff.source"),
        "Show diff source",
        SHOW_SOURCE_GLYPH,
        tokens,
        on_toggle,
    );
    let wrapped = options
        .wrapped_code_keys
        .is_some_and(|keys| keys.contains(block_id));
    let preview = (diffs.mount)(&block, wrapped);
    render_code_card(
        block_id,
        language,
        code,
        highlights,
        tokens,
        options,
        CodeCardParts {
            leading_actions: vec![show_source],
            title: Some(preview.title),
            body: Some(preview.body),
            frame: Some(("diff", Role::Code, preview.label)),
            ..CodeCardParts::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::{MarkdownBlock, parse_markdown};

    #[test]
    fn diff_keys_follow_the_block_and_its_body() {
        let a = diff_fence_key("m1-b0", "@@ -1 +1 @@\n-a\n+b");
        assert_eq!(a, diff_fence_key("m1-b0", "@@ -1 +1 @@\n-a\n+b"));
        assert_ne!(a, diff_fence_key("m1-b1", "@@ -1 +1 @@\n-a\n+b"));
        assert_ne!(a, diff_fence_key("m1-b0", "@@ -1 +1 @@\n-a\n+c"));
        assert!(a.starts_with("m1-b0@"));
    }

    #[test]
    fn only_diff_fences_are_diff_fences() {
        for language in ["diff", "Diff", " DIFF "] {
            assert!(is_diff_language(language), "{language}");
        }
        for language in ["patch", "udiff", "", "diff-js", "git"] {
            assert!(!is_diff_language(language), "{language}");
        }
    }

    /// The language is the info string's first word, whatever the fence characters, the
    /// indentation or a title after it.
    #[test]
    fn a_diff_fence_is_found_by_its_first_word_and_stays_open_until_closed() {
        let body = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b";
        for (text, language, open) in [
            (format!("```diff\n{body}\n```"), Some("diff"), false),
            (format!("~~~ DIFF\n{body}\n~~~"), Some("DIFF"), false),
            (
                format!("```Diff title=\"x.ts\"\n{body}\n```"),
                Some("Diff"),
                false,
            ),
            (format!("  ```diff\n  {body}\n  ```"), Some("diff"), false),
            (format!("```patch\n{body}\n```"), Some("patch"), false),
            (format!("```\n{body}\n```"), None, false),
            (format!("```diff\n{body}"), Some("diff"), true),
            (format!("```diff\n{body}\n``"), Some("diff"), true),
        ] {
            let blocks = parse_markdown(&text);
            let Some(MarkdownBlock::CodeBlock {
                language: found,
                open: is_open,
                code,
                ..
            }) = blocks.first()
            else {
                panic!("a code block for {text:?}");
            };
            assert_eq!(found.as_deref(), language, "{text:?}");
            assert_eq!(*is_open, open, "{text:?}");
            if !open && !text.starts_with("  ") {
                assert_eq!(code.as_str(), body, "exact body of {text:?}");
            }
        }
    }
}
