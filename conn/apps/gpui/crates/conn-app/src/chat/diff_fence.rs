//! Unified diffs in chat messages.
//!
//! `conn-markdown` draws the card of a closed `diff` fence and asks the chat, through
//! [`markdown::DiffFenceOptions`], whether it can draw its rows and for its title and rows. The
//! chat reads the fence with the Diff panel's fence adapter ([`chat_fence`]) and draws it with
//! the panel's own unified rows, palette and per-file highlighting, on the chat's code surface.
//! A fence the adapter cannot read in full, or one too large to lay out at once, stays source.
//!
//! A block's reading and highlighting are kept by its key ([`markdown::diff_fence_key`]: message,
//! place, body) and redone only for another body or theme. Which blocks show source is kept by
//! the same key. A thread switch clears it all.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use conn_panel_diff::chat_fence::{self, FenceDiff, FenceFile};
use conn_panel_diff::{
    DiffPalette, FileHighlight, RowShape, change_counts, hunk_header_row, unified_line_row,
};
use conn_state::diff_parser::{DiffLine, DiffLineKind};
use conn_theme::Tokens;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    SharedString, Styled as _, TestSupportExt as _, div, px,
};

use super::ChatView;
use super::card_face::{
    CARD_BODY_RADIUS_PX, CARD_HEADER_PAD_PX, CARD_ICON_GAP_PX, CARD_ICON_PX, CARD_META_LINE_PX,
    CARD_TEXT_PX,
};
use super::color::hsla;
use super::markdown::{self, DiffFenceBlock, DiffFencePreview};
use crate::a11y::ConnA11yExt as _;

/// The highlighter's own limit: a larger fence would draw without colour.
const PREVIEW_MAX_BYTES: usize = 512 * 1024;
/// A message lays out all of its rows at once; a longer diff stays source.
const PREVIEW_MAX_ROWS: usize = 2_000;
/// Readings kept at once. A thread rarely holds more diff blocks; past it they are read again.
const PREPARED_LIMIT: usize = 64;

/// A fence's reading and its highlighting in one theme.
#[derive(Debug)]
struct Prepared {
    diff: FenceDiff,
    highlights: RefCell<Option<(Tokens, Rc<[FileHighlight]>)>>,
}

impl Prepared {
    /// Each file's spans in `tokens`' colours, highlighted again only for another theme.
    fn highlights(&self, tokens: &Tokens) -> Rc<[FileHighlight]> {
        let mut cached = self.highlights.borrow_mut();
        if let Some((for_tokens, highlights)) = cached.as_ref()
            && for_tokens == tokens
        {
            return Rc::clone(highlights);
        }
        let highlights: Rc<[FileHighlight]> = self
            .diff
            .files
            .iter()
            .map(|file| FileHighlight::new(&file.diff, tokens))
            .collect();
        *cached = Some((tokens.clone(), Rc::clone(&highlights)));
        highlights
    }
}

type PreparedCache = Rc<RefCell<HashMap<String, Option<Rc<Prepared>>>>>;

/// The chat's diff fence state ([`ChatView::diff_fences`]).
#[derive(Debug, Default)]
pub(super) struct ChatDiffFences {
    /// Blocks the reader switched to source.
    pub(super) source_keys: HashSet<String>,
    /// Each block's reading, `None` when it stays source. Shared with the render hooks.
    prepared: PreparedCache,
}

impl ChatDiffFences {
    /// Forgets every block: another thread shows.
    pub(super) fn clear(&mut self) {
        self.source_keys.clear();
        self.prepared.borrow_mut().clear();
    }
}

/// The block's reading, read once per key.
fn prepare(cache: &PreparedCache, block: &DiffFenceBlock) -> Option<Rc<Prepared>> {
    if let Some(found) = cache.borrow().get(&block.key) {
        return found.clone();
    }
    let prepared = (block.source.len() <= PREVIEW_MAX_BYTES)
        .then(|| chat_fence::parse_fence(&block.source))
        .flatten()
        .filter(|diff| diff.row_count() <= PREVIEW_MAX_ROWS)
        .map(|diff| {
            Rc::new(Prepared {
                diff,
                highlights: RefCell::new(None),
            })
        });
    let mut cache = cache.borrow_mut();
    if cache.len() >= PREPARED_LIMIT {
        cache.clear();
    }
    cache.insert(block.key.clone(), prepared.clone());
    prepared
}

/// A path whose folders give way before its file name: `src/very/long/` truncates, `name.rs`
/// stays.
fn path_label(path: &str, tokens: &Tokens) -> AnyElement {
    let (folders, name) = match path.rfind('/') {
        Some(at) => path.split_at(at + 1),
        None => ("", path),
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .overflow_hidden()
        .text_size(px(CARD_TEXT_PX))
        .line_height(px(CARD_META_LINE_PX))
        .whitespace_nowrap()
        .when(!folders.is_empty(), |el| {
            el.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(tokens.muted_foreground))
                    .child(folders.to_owned()),
            )
        })
        .child(
            div()
                .flex_shrink_0()
                .text_color(hsla(tokens.foreground))
                .child(name.to_owned()),
        )
        .into_any_element()
}

/// A file's icon, path and counts, as one header line.
fn file_title(file: &FenceFile, pal: &DiffPalette, tokens: &Tokens) -> AnyElement {
    let path = &file.diff.display_path;
    let icon = conn_ui::file_icons::file_icon(path, tokens.appearance);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(CARD_ICON_GAP_PX))
        .min_w_0()
        .child(
            div()
                .flex_shrink_0()
                .child(conn_ui::file_icons::icon_img(icon.asset, CARD_ICON_PX)),
        )
        .child(path_label(path, tokens))
        .child(change_counts(file.diff.additions, file.diff.deletions, pal))
        .into_any_element()
}

/// The card's title: the file of a one-file diff, else the number of files, with the counts.
fn title(diff: &FenceDiff, pal: &DiffPalette, tokens: &Tokens) -> AnyElement {
    if let [file] = diff.files.as_slice()
        && file.named
    {
        return file_title(file, pal, tokens);
    }
    let (additions, deletions) = diff.files.iter().fold((0, 0), |(a, d), file| {
        (a + file.diff.additions, d + file.diff.deletions)
    });
    let label = match diff.files.len() {
        1 => "Diff".to_owned(),
        files => format!("Diff · {files} files"),
    };
    summary_title(label, additions, deletions, pal, tokens)
}

/// A muted label and counts, for a diff with no one file to name.
fn summary_title(
    label: String,
    additions: usize,
    deletions: usize,
    pal: &DiffPalette,
    tokens: &Tokens,
) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(CARD_ICON_GAP_PX))
        .min_w_0()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(CARD_TEXT_PX))
                .line_height(px(CARD_META_LINE_PX))
                .text_color(hsla(tokens.muted_foreground))
                .child(label),
        )
        .child(change_counts(additions, deletions, pal))
        .into_any_element()
}

/// A `\ No newline at end of file` marker, unnumbered, in the line column.
fn marker_line(text: &str) -> DiffLine {
    DiffLine {
        kind: DiffLineKind::Context,
        old_line: None,
        new_line: None,
        text: text.to_owned(),
    }
}

/// Every file's hunks as the Diff panel's unified rows. The first and the last of them have the round
/// corners of the card's body they fill.
fn rows(
    block_id: &str,
    prepared: &Prepared,
    pal: &DiffPalette,
    tokens: &Tokens,
    wrapped: bool,
) -> AnyElement {
    let mono = SharedString::from(conn_ui::theme::MONO_FONT);
    let highlights = prepared.highlights(tokens);
    let files = &prepared.diff.files;
    let titled = files.len() > 1;
    // A title over the first hunk has no fill of its own.
    let mut top_radius_px = if titled { 0.0 } else { CARD_BODY_RADIUS_PX };
    let mut left: usize = prepared.diff.row_count();
    let mut shape = || {
        left = left.saturating_sub(1);
        RowShape {
            line_px: markdown::CODE_LINE_HEIGHT_PX,
            top_radius_px: std::mem::take(&mut top_radius_px),
            bottom_radius_px: if left == 0 { CARD_BODY_RADIUS_PX } else { 0.0 },
        }
    };
    let mut body = div().flex().flex_col().w_full().min_w_0();
    for (index, file) in files.iter().enumerate() {
        let highlight = highlights.get(index);
        let label = if file.named {
            format!("Changes in {}", file.diff.display_path)
        } else {
            "Changes".to_owned()
        };
        let mut section = div()
            .id(SharedString::from(format!("diff-file-{block_id}-{index}")))
            .a11y_group(format!("chat.md.{block_id}.diff.file.{index}"), label)
            .test_support()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0();
        if titled {
            section = section.child(
                div()
                    .w_full()
                    .px(px(CARD_HEADER_PAD_PX))
                    .py(px(5.0))
                    .when(index > 0, |el| el.border_t_1().border_color(pal.divider()))
                    .child(if file.named {
                        file_title(file, pal, tokens)
                    } else {
                        summary_title(
                            "Diff".to_owned(),
                            file.diff.additions,
                            file.diff.deletions,
                            pal,
                            tokens,
                        )
                    }),
            );
        }
        for (hunk_index, hunk) in file.diff.hunks.iter().enumerate() {
            section = section.child(hunk_header_row(
                hunk.header.clone(),
                hunk_index > 0 || titled,
                pal,
                &mono,
                shape(),
            ));
            let mut markers = file
                .no_newline
                .iter()
                .filter(|(at_hunk, _, _)| *at_hunk == hunk_index)
                .peekable();
            for (line_index, line) in hunk.lines.iter().enumerate() {
                let spans = highlight.and_then(|h| h.spans(hunk_index, line_index));
                section =
                    section.child(unified_line_row(line, spans, pal, &mono, wrapped, shape()));
                while let Some((_, _, text)) =
                    markers.next_if(|(_, before, _)| *before == line_index + 1)
                {
                    section = section.child(unified_line_row(
                        &marker_line(text),
                        None,
                        pal,
                        &mono,
                        wrapped,
                        shape(),
                    ));
                }
            }
        }
        body = body.child(section);
    }
    body.into_any_element()
}

impl ChatView {
    /// How this chat draws the `diff` fences of its messages.
    pub(super) fn diff_fence_options(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> markdown::DiffFenceOptions<'_> {
        let cache = Rc::clone(&self.diff_fences.prepared);
        let eligible = Rc::new(move |block: &DiffFenceBlock| prepare(&cache, block).is_some());
        let cache = Rc::clone(&self.diff_fences.prepared);
        let tokens = self.tokens.clone();
        let mount = Rc::new(move |block: &DiffFenceBlock, wrapped: bool| {
            let pal = DiffPalette::on(&tokens, tokens.code_background);
            let Some(prepared) = prepare(&cache, block) else {
                // `eligible` said yes for this key; an empty card is all that is left.
                return DiffFencePreview {
                    title: div().into_any_element(),
                    body: div().into_any_element(),
                    label: "Diff".to_owned(),
                };
            };
            let diff = &prepared.diff;
            let label = match diff.files.as_slice() {
                [file] if file.named => format!("Diff of {}", file.diff.display_path),
                [_] => "Diff".to_owned(),
                files => format!("Diff of {} files", files.len()),
            };
            DiffFencePreview {
                title: title(diff, &pal, &tokens),
                body: rows(&block.block_id, &prepared, &pal, &tokens, wrapped),
                label,
            }
        });
        let view = cx.entity().downgrade();
        markdown::DiffFenceOptions {
            source_keys: &self.diff_fences.source_keys,
            eligible,
            mount,
            on_toggle_source: Rc::new(move |key, _window, cx| {
                let _ = view.update(cx, |view, cx| view.toggle_diff_fence_source(key, cx));
            }),
        }
    }

    /// Switches a block between its rows and its source.
    pub(super) fn toggle_diff_fence_source(&mut self, key: String, cx: &mut Context<'_, Self>) {
        if !self.diff_fences.source_keys.remove(&key) {
            self.diff_fences.source_keys.insert(key.clone());
        }
        self.remeasure_for_block(super::diagram::block_id(&key));
        cx.notify();
    }
}

#[cfg(test)]
impl ChatView {
    /// Test helper: blocks shown as source and readings kept.
    pub(crate) fn diff_fence_state_sizes_for_test(&self) -> (usize, usize) {
        (
            self.diff_fences.source_keys.len(),
            self.diff_fences.prepared.borrow().len(),
        )
    }

    /// Test helper: whether block `key`'s reading holds highlighting for the chat's theme.
    pub(crate) fn diff_fence_highlighted_for_test(&self, key: &str) -> Option<Rc<[FileHighlight]>> {
        let prepared = self.diff_fences.prepared.borrow();
        let prepared = prepared.get(key)?.as_ref()?;
        let cached = prepared.highlights.borrow();
        cached
            .as_ref()
            .filter(|(tokens, _)| *tokens == self.tokens)
            .map(|(_, highlights)| Rc::clone(highlights))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(source: &str) -> DiffFenceBlock {
        DiffFenceBlock {
            key: markdown::diff_fence_key("m1-b0", source),
            block_id: "m1-b0".to_owned(),
            source: source.to_owned(),
        }
    }

    #[test]
    fn a_reading_is_kept_per_key_and_reused() {
        let cache = PreparedCache::default();
        let good = block("@@ -1 +1 @@\n-a\n+b");
        let first = prepare(&cache, &good).expect("read");
        let again = prepare(&cache, &good).expect("read");
        assert!(Rc::ptr_eq(&first, &again), "read once");
        assert!(prepare(&cache, &block("not a diff")).is_none());
        assert_eq!(cache.borrow().len(), 2, "a failed reading is kept too");
    }

    #[test]
    fn highlighting_is_redone_only_for_another_theme() {
        let cache = PreparedCache::default();
        let prepared = prepare(
            &cache,
            &block(
                "--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-let a = \"/*\";\n+let b = 1; /* x\n+ y */",
            ),
        )
        .expect("read");
        let tokens = |id: &str| {
            Tokens::derive(&conn_theme::theme_by_id(id).unwrap_or_else(|| panic!("{id}")))
        };
        let (dark, light) = (tokens("dark-ocean"), tokens("conn-light"));
        let a = prepared.highlights(&dark);
        assert!(Rc::ptr_eq(&a, &prepared.highlights(&dark)));
        let b = prepared.highlights(&light);
        assert!(!Rc::ptr_eq(&a, &b));
        // The block comment opened on one line colours the next one too.
        let comment = b[0].spans(0, 2).expect("spans");
        let plain = b[0].spans(0, 1).expect("spans");
        assert_ne!(comment[0].color, plain[0].color, "multiline comment");
    }

    #[test]
    fn a_diff_too_large_to_lay_out_stays_source() {
        let cache = PreparedCache::default();
        let mut long = String::from("@@ -1,3000 +1,3000 @@\n");
        for _ in 0..3000 {
            long.push_str(" same\n");
        }
        assert!(prepare(&cache, &block(long.trim_end())).is_none());
    }
}
