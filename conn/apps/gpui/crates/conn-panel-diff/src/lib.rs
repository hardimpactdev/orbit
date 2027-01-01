//! Diff right-panel surface: a docked bar (`toolbar`), a toggleable list of the changed files,
//! and one continuous multi-file diff with sticky file headers, Conn's gutter tints and clean
//! T-junction split.
//!
//! Every changed file is flattened into rows of one virtualized `ListState`, and the list of files
//! is virtualized too, so only rows near the viewport are built. GPUI has no `position: sticky`;
//! the current file's header is drawn as an overlay from the list's scroll offset and pushed up by
//! the next file's header.

#![forbid(unsafe_code)]

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use conn_client::Connection;
use conn_contract::rpc::orchestration::{get_full_thread_diff, get_turn_diff};
use conn_contract::{
    OrchestrationGetFullThreadDiffInput, OrchestrationGetTurnDiffInput, ReviewBranchCommitsInput,
    ReviewBranchCommitsResult, ReviewBranchCommitsResultCommitsItem, ReviewDiffPreviewInput,
    ReviewDiffPreviewInputSourceKind, ReviewDiffPreviewResult, ReviewDiffPreviewSourceKind,
    VcsListRefsInput, VcsListRefsResult,
};
use conn_theme::{Appearance, Rgba, Tokens, color_mix_oklab, color_mix_srgb};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::InputState;
use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarHandle};
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Bounds, Context, CursorStyle, Entity, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, ListAlignment, ListOffset, ListState, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render,
    ScrollHandle, SharedString, Size, Styled, Subscription, Window, canvas, div, list, point, px,
    relative, size, uniform_list,
};
use serde_json::{Value, json};

use conn_state::diff_parser::{DiffFile, DiffLine, DiffLineKind, parse_unified_diff};
use conn_state::review_coordinates::ReviewSide;
use conn_theme::highlight::{HighlightSpan, highlight_lines};
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome;
use conn_ui::color::to_hsla;
use conn_ui::file_icons;
use conn_ui::icons::superhero_icon;

pub mod chat_fence;
mod definition_pointer;
#[cfg(test)]
mod definition_pointer_tests;
pub mod definitions;
pub mod pull_request;
mod review_rows;
pub mod review_submit;
pub mod review_threads;
mod thread_rows;
mod toolbar;

use definition_pointer::{CodeCell, DefinitionHover};
pub use definitions::{
    DefinitionCandidate, DefinitionRefusal, PullRequestDefinitionLookup, PullRequestDefinitions,
};
pub use pull_request::{
    InvalidPullRequestSource, PullRequestContentsFuture, PullRequestContentsLoader,
    PullRequestDiffError, PullRequestDiffSource,
};
pub use review_submit::{
    DraftDetached, InlineDraft, PullRequestKey, PullRequestReviewClient, PullRequestReviewHub,
    ReviewDrafts, ReviewHubFuture, ReviewSubmitError, ReviewVerdict,
};
use review_threads::ThreadsLoad;
pub use review_threads::{
    PullRequestThreadsConnServer, PullRequestThreadsLoader, ReviewThreadError, ReviewThreadLayout,
    ReviewThreadsState,
};
use toolbar::{MenuTarget, PanelFit, ToolbarMenu};

const FILE_LIST_WIDTH_PX: f32 = 216.0;
const FILE_LIST_MIN_WIDTH_PX: f32 = 140.0;
const FILE_LIST_MAX_WIDTH_PX: f32 = 420.0;
/// The share of a narrow panel the list takes at most.
const FILE_LIST_NARROW_SHARE: f32 = 0.45;
/// What the list leaves the diff in a wider panel: room for a file header's icon, counts and
/// checkbox, and about what the narrow share leaves it.
const DIFF_BODY_MIN_WIDTH_PX: f32 = 200.0;
const SPLIT_LINE_PX: f32 = 1.0;
/// From one row of the list to the next. Half of it belongs to the row on either side, so the
/// pointer is always on one.
const FILE_ROW_GAP_PX: f32 = 2.0;
const FILE_ICON_PX: f32 = 14.0;
const UI_TEXT_PX: f32 = 13.0;
const UI_LINE_HEIGHT_PX: f32 = 20.0;
/// File header height, its line included. The sticky overlay and the in-list header share it.
const FILE_HEADER_HEIGHT_PX: f32 = 34.0;
const HEADER_LINE_PX: f32 = 1.0;
/// Puts the middle of a header level with that of the list's first row, which starts one inset
/// under the same line.
const FILE_HEADER_PAD_TOP_PX: f32 =
    2.0 * chrome::BAR_INSET_PX + chrome::BAR_CONTROL_PX - FILE_HEADER_HEIGHT_PX + HEADER_LINE_PX;
const VIEWED_BOX_PX: f32 = 14.0;
/// Space under each file's last line, before the 1px line over the next header.
const FILE_END_GAP_PX: f32 = 12.0;
/// Space under the last file so its final line is not flush with the panel edge.
const LIST_TAIL_PX: f32 = 24.0;
/// Rows built past the viewport on each side.
const LIST_OVERDRAW_PX: f32 = 480.0;

#[derive(Clone, Debug)]
enum DiffLoadState {
    Empty,
    Loading,
    Loaded(Rc<[DiffFile]>),
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoticeKind {
    Binary,
    NoLines,
}

/// One virtualized row of the continuous diff. Rows hold indices into the loaded files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffRow {
    Header {
        file: usize,
    },
    Notice {
        file: usize,
        kind: NoticeKind,
    },
    Hunk {
        file: usize,
        hunk: usize,
    },
    Line {
        file: usize,
        hunk: usize,
        line: usize,
    },
    Split {
        file: usize,
        hunk: usize,
        left: Option<usize>,
        right: Option<usize>,
    },
    /// A review thread of the pull request file, under its row or in the unplaced section.
    Thread {
        file: usize,
        slot: ThreadSlot,
    },
    /// The review threads' load state and the heading of the unplaced section.
    ThreadsStatus {
        file: usize,
    },
    /// A new inline comment, under the row it is drafted on.
    Draft {
        file: usize,
        id: u64,
    },
    /// The pending review: drafts off this view, the summary and the verdict buttons.
    Review {
        file: usize,
    },
    FileEnd {
        file: usize,
    },
    Tail,
}

/// Where a [`DiffRow::Thread`] finds its thread in the loaded [`ReviewThreadLayout`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThreadSlot {
    Placed(usize),
    Unplaced(usize),
}

/// Syntax spans of one file. The file's lines are highlighted together, so a string or comment
/// that spans lines keeps its colour on each of them.
#[derive(Debug)]
pub struct FileHighlight {
    lines: Vec<Vec<HighlightSpan>>,
    /// Index of each hunk's first line in `lines`.
    hunk_base: Vec<usize>,
}

impl FileHighlight {
    /// Highlights every hunk line of `file` as its path's language.
    #[must_use]
    pub fn new(file: &DiffFile, tokens: &Tokens) -> Self {
        let mut source = String::new();
        let mut hunk_base = Vec::with_capacity(file.hunks.len());
        let mut count = 0usize;
        for hunk in &file.hunks {
            hunk_base.push(count);
            count += hunk.lines.len();
            for line in &hunk.lines {
                source.push_str(&line.text);
                source.push('\n');
            }
        }
        let lines = highlight_lines(&file.display_path, &source, tokens);
        Self { lines, hunk_base }
    }

    /// The spans of line `line` of hunk `hunk`.
    #[must_use]
    pub fn spans(&self, hunk: usize, line: usize) -> Option<&[HighlightSpan]> {
        let base = self.hunk_base.get(hunk)?;
        self.lines.get(base + line).map(Vec::as_slice)
    }
}

/// Diff row and gutter colors derived from the theme (`lib/diffRendering.ts`).
#[derive(Clone, Copy, Debug)]
pub struct DiffPalette {
    code_fg: Hsla,
    ui_fg: Hsla,
    muted: Hsla,
    gutter_fg: Hsla,
    divider: Hsla,
    added: Hsla,
    removed: Hsla,
    added_bg: Hsla,
    added_gutter_bg: Hsla,
    removed_bg: Hsla,
    removed_gutter_bg: Hsla,
    separator_bg: Hsla,
    card_bg: Hsla,
}

impl DiffPalette {
    /// The right panel's colours.
    #[must_use]
    pub fn new(tokens: &Tokens) -> Self {
        // The rows and gutters mix into the card they stand on.
        Self {
            divider: chrome::bar_line(tokens),
            ..Self::on(tokens, chrome::card_solid_fill(tokens))
        }
    }

    /// The rule between rows, files and gutters.
    #[must_use]
    pub fn divider(&self) -> Hsla {
        self.divider
    }

    /// The colours of rows drawn on `code_bg`: the row and gutter tints mix into it.
    #[must_use]
    pub fn on(tokens: &Tokens, code_bg: Rgba) -> Self {
        let is_dark = tokens.appearance == Appearance::Dark;
        let line_weight = if is_dark { 0.70 } else { 0.50 };
        let gutter_weight = if is_dark { 0.60 } else { 0.35 };
        Self {
            code_fg: to_hsla(tokens.code_foreground),
            ui_fg: to_hsla(tokens.foreground),
            muted: to_hsla(tokens.muted_foreground),
            gutter_fg: to_hsla(tokens.muted_foreground.with_alpha(0.65)),
            divider: to_hsla(tokens.shell_divider),
            added: to_hsla(tokens.diff_added),
            removed: to_hsla(tokens.diff_removed),
            added_bg: to_hsla(color_mix_srgb(
                code_bg,
                line_weight,
                tokens.diff_added_background,
            )),
            added_gutter_bg: to_hsla(color_mix_srgb(
                code_bg,
                gutter_weight,
                tokens.diff_added_background,
            )),
            removed_bg: to_hsla(color_mix_srgb(
                code_bg,
                line_weight,
                tokens.diff_removed_background,
            )),
            removed_gutter_bg: to_hsla(color_mix_srgb(
                code_bg,
                gutter_weight,
                tokens.diff_removed_background,
            )),
            separator_bg: to_hsla(color_mix_srgb(code_bg, 0.95, tokens.code_foreground)),
            card_bg: to_hsla(code_bg),
        }
    }
}

/// Flattens files into list rows and returns each file's header row index.
#[cfg(test)]
fn build_rows(files: &[DiffFile], mode: DiffViewMode) -> (Vec<DiffRow>, Vec<usize>) {
    build_rows_with_threads(files, mode, None, &ReviewRowExtras::default())
}

/// New inline drafts and the review card of the pull request file (always file 0).
#[derive(Debug, Default)]
struct ReviewRowExtras {
    drafts: Vec<review_submit::DraftAnchor>,
    card: bool,
}

/// Flattens files into list rows like [`build_rows`], with the review threads of the pull
/// request file (always file 0) under the exact row each is anchored on, and every thread that
/// cannot be anchored in a section after the file's lines.
fn build_rows_with_threads(
    files: &[DiffFile],
    mode: DiffViewMode,
    threads: Option<&ThreadsLoad>,
    extras: &ReviewRowExtras,
) -> (Vec<DiffRow>, Vec<usize>) {
    let layout = match threads {
        Some(ThreadsLoad::Loaded(layout)) => Some(layout),
        _ => None,
    };
    // Placed threads anchored on one hunk line, in provider order.
    let placed_at = |hunk: usize, line: usize| {
        layout.into_iter().flat_map(move |layout| {
            layout
                .placed
                .iter()
                .enumerate()
                .filter(move |(_, placed)| placed.anchor.hunk == hunk && placed.anchor.row == line)
                .map(|(index, _)| ThreadSlot::Placed(index))
        })
    };
    // Threads first, then drafts, under one hunk line.
    let under = |file: usize, hunk: usize, line: usize| {
        placed_at(hunk, line)
            .map(move |slot| DiffRow::Thread { file, slot })
            .chain(
                extras
                    .drafts
                    .iter()
                    .filter(move |draft| draft.hunk == hunk && draft.row == line)
                    .map(move |draft| DiffRow::Draft { file, id: draft.id }),
            )
    };
    let mut rows = Vec::new();
    let mut starts = Vec::with_capacity(files.len());
    for (file_idx, file) in files.iter().enumerate() {
        starts.push(rows.len());
        rows.push(DiffRow::Header { file: file_idx });
        if file.is_binary {
            rows.push(DiffRow::Notice {
                file: file_idx,
                kind: NoticeKind::Binary,
            });
        } else if file.hunks.is_empty() {
            rows.push(DiffRow::Notice {
                file: file_idx,
                kind: NoticeKind::NoLines,
            });
        } else {
            for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
                rows.push(DiffRow::Hunk {
                    file: file_idx,
                    hunk: hunk_idx,
                });
                match mode {
                    DiffViewMode::Split => {
                        for (left, right) in pair_split_diff_rows(&hunk.lines) {
                            rows.push(DiffRow::Split {
                                file: file_idx,
                                hunk: hunk_idx,
                                left,
                                right,
                            });
                            if file_idx == 0 {
                                // A context line sits on both sides: its threads come once.
                                let right = right.filter(|right| Some(*right) != left);
                                for line in left.into_iter().chain(right) {
                                    rows.extend(under(file_idx, hunk_idx, line));
                                }
                            }
                        }
                    }
                    DiffViewMode::Unified => {
                        for line in 0..hunk.lines.len() {
                            rows.push(DiffRow::Line {
                                file: file_idx,
                                hunk: hunk_idx,
                                line,
                            });
                            if file_idx == 0 {
                                rows.extend(under(file_idx, hunk_idx, line));
                            }
                        }
                    }
                }
            }
        }
        if file_idx == 0
            && let Some(load) = threads
        {
            let status = match load {
                ThreadsLoad::Idle => false,
                ThreadsLoad::Loading | ThreadsLoad::Failed(_) => true,
                ThreadsLoad::Loaded(layout) => layout.truncated || !layout.unplaced.is_empty(),
            };
            if status {
                rows.push(DiffRow::ThreadsStatus { file: file_idx });
            }
            if let Some(layout) = layout {
                rows.extend((0..layout.unplaced.len()).map(|index| DiffRow::Thread {
                    file: file_idx,
                    slot: ThreadSlot::Unplaced(index),
                }));
            }
        }
        if file_idx == 0 && extras.card {
            rows.push(DiffRow::Review { file: file_idx });
        }
        rows.push(DiffRow::FileEnd { file: file_idx });
    }
    if !files.is_empty() {
        rows.push(DiffRow::Tail);
    }
    (rows, starts)
}

/// The file whose section contains `row`. Rows past the end belong to the last file.
fn file_for_row(file_starts: &[usize], row: usize) -> usize {
    file_starts
        .partition_point(|&start| start <= row)
        .saturating_sub(1)
}

/// How far the sticky header moves up (zero or negative) while the next file's header, whose top
/// sits `next_header_top` px under the viewport top, pushes it out.
fn sticky_push(next_header_top: f32) -> f32 {
    (next_header_top - FILE_HEADER_HEIGHT_PX).min(0.0)
}

/// The widest the file list may show in a panel of `panel_width`.
fn file_list_cap(panel_width: Option<f32>) -> f32 {
    match (PanelFit::of(panel_width), panel_width) {
        (PanelFit::Narrow, Some(width)) => width * FILE_LIST_NARROW_SHARE,
        (_, Some(width)) => {
            (width - SPLIT_LINE_PX - DIFF_BODY_MIN_WIDTH_PX).min(FILE_LIST_MAX_WIDTH_PX)
        }
        (_, None) => FILE_LIST_MAX_WIDTH_PX,
    }
}

/// A drag of the line between the list and the diff.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SplitDrag {
    from_x: f32,
    /// The list's width on screen when the drag began, so the line follows the pointer at once.
    shown: f32,
    /// The width the reader had chosen, which the panel may be too narrow to show in full.
    preferred: f32,
}

impl SplitDrag {
    /// The width to keep with the pointer at `x`. At the panel's cap a wider choice of before
    /// stays.
    fn width_at(self, x: f32, cap: f32) -> f32 {
        let wanted =
            (self.shown + x - self.from_x).clamp(FILE_LIST_MIN_WIDTH_PX, FILE_LIST_MAX_WIDTH_PX);
        if wanted >= cap {
            self.preferred.max(cap).min(FILE_LIST_MAX_WIDTH_PX)
        } else {
            wanted
        }
    }
}

/// The diff's scroll position for its scrollbar, which starts under the pinned header: over it,
/// the bar would take presses meant for the header's checkbox.
#[derive(Clone)]
struct ScrollbarUnderHeader(ListState);

impl ScrollbarHandle for ScrollbarUnderHeader {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        let bounds = self.0.viewport_bounds();
        let header = px(FILE_HEADER_HEIGHT_PX).min(bounds.size.height);
        Bounds::new(
            bounds.origin + point(px(0.0), header),
            size(bounds.size.width, bounds.size.height - header),
        )
    }

    fn offset(&self) -> Point<Pixels> {
        ScrollbarHandle::offset(&self.0)
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        ScrollbarHandle::set_offset(&self.0, offset);
    }

    fn content_size(&self) -> Size<Pixels> {
        self.viewport_bounds().size + self.0.max_offset_for_scrollbar().into()
    }

    fn start_drag(&self) {
        ScrollbarHandle::start_drag(&self.0);
    }

    fn end_drag(&self) {
        ScrollbarHandle::end_drag(&self.0);
    }
}

/// A request from the timeline to show one turn's diff, optionally on one file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DiffFocus {
    /// Checkpoint ordinal of the turn; `None` shows every turn.
    turn: Option<i64>,
    file: Option<String>,
}

/// The scope that diffs turn `to` against the turn before it, as the scope menu lists it:
/// the previous ready checkpoint when known, else the one just before `to`.
fn turn_scope(to: i64, available_turns: &[i64]) -> DiffScope {
    let from = if available_turns.is_empty() {
        (to - 1).max(0)
    } else {
        available_turns
            .iter()
            .copied()
            .filter(|&turn| turn < to)
            .max()
            .unwrap_or(0)
    };
    DiffScope::Turn { from, to }
}

/// The scope a load runs with once it has the thread's refreshed checkpoints. A turn diffs
/// against the checkpoint before it in that list (web's `fromTurnCount`), never against the
/// panel's cached one, which misses turns that finished since the panel last loaded.
fn request_scope(scope: &DiffScope, fresh_turns: &[i64]) -> DiffScope {
    match scope {
        DiffScope::Turn { to, .. } if !fresh_turns.is_empty() => turn_scope(*to, fresh_turns),
        other => other.clone(),
    }
}

/// Index of the file a chat path points at. The path is workspace-relative, but one that
/// carries a leading `./` or extra directories still matches by its trailing segments.
fn find_file_for_path(files: &[DiffFile], path: &str) -> Option<usize> {
    let wanted = path.trim().trim_start_matches("./");
    if wanted.is_empty() {
        return None;
    }
    fn paths(file: &DiffFile) -> impl Iterator<Item = &str> {
        [file.new_path.as_deref(), file.old_path.as_deref()]
            .into_iter()
            .flatten()
    }
    // An exact path wins: `package.json` is the root file even after `apps/web/package.json`.
    let exact = files.iter().position(|file| {
        paths(file).any(|candidate| candidate == wanted) || file.display_path == wanted
    });
    exact.or_else(|| {
        files.iter().position(|file| {
            paths(file).any(|candidate| {
                candidate.ends_with(&format!("/{wanted}"))
                    || wanted.ends_with(&format!("/{candidate}"))
            })
        })
    })
}

/// Begins the key of a branch compared with the automatic base, before the branch that base is.
const AUTOMATIC_BASE_KEY: &str = "branch:automatic:";

/// Identity of the diff a viewed mark belongs to. Marks survive a refresh of the same scope and
/// base branch, and come back when the reader returns to that scope. The automatic base is told
/// apart from a chosen branch of any name, and from itself once it is another branch.
fn viewed_scope_key(
    scope: &DiffScope,
    base_ref: Option<&str>,
    resolved_base_ref: Option<&str>,
) -> String {
    match (scope, base_ref) {
        (DiffScope::Branch, Some(name)) => format!("branch:named:{name}"),
        (DiffScope::Branch, None) => {
            format!(
                "{AUTOMATIC_BASE_KEY}{}",
                resolved_base_ref.unwrap_or_default()
            )
        }
        (other, _) => format!("{other:?}"),
    }
}

/// Whether two keys come from the same choice in the bar, so that a reload keeps the reader's
/// file. The automatic base may be another branch by then: that is another comparison for the
/// marks, but the reader chose nothing else.
fn is_same_choice(before: &str, now: &str) -> bool {
    before == now || (before.starts_with(AUTOMATIC_BASE_KEY) && now.starts_with(AUTOMATIC_BASE_KEY))
}

/// What one read of a thread or Git scope brought.
struct LoadedScope {
    /// The scope the panel asked for, and the one read with the thread's current checkpoints.
    requested: DiffScope,
    scope: DiffScope,
    /// The base the reader chose; `None` for the automatic one.
    base_ref: Option<String>,
    resolved_base_ref: Option<String>,
    resolved_head_ref: Option<String>,
    turns: Vec<i64>,
    commits: Vec<ReviewBranchCommitsResultCommitsItem>,
    /// The file on show before the read, and the key of the diff it was in.
    selected: Option<(String, String)>,
    files: Result<Vec<DiffFile>, String>,
}

/// Hash of a file's diff content. A viewed mark holds only while the fingerprint is unchanged.
fn file_fingerprint(file: &DiffFile) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    file.is_binary.hash(&mut hasher);
    // The blob hashes change with the content, also where no line does (binaries, mode-only).
    file.index.hash(&mut hasher);
    for hunk in &file.hunks {
        hunk.header.hash(&mut hasher);
        for line in &hunk.lines {
            let kind: u8 = match line.kind {
                DiffLineKind::Context => 0,
                DiffLineKind::Added => 1,
                DiffLineKind::Removed => 2,
            };
            kind.hash(&mut hasher);
            line.text.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// How much the loaded files hold. It is counted once, when they load: the bar shows it on every
/// scroll step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DiffTotals {
    files: usize,
    additions: usize,
    deletions: usize,
}

impl DiffTotals {
    fn of(files: &[DiffFile]) -> Self {
        Self {
            files: files.len(),
            additions: files.iter().map(|file| file.additions).sum(),
            deletions: files.iter().map(|file| file.deletions).sum(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DiffViewMode {
    #[default]
    Unified,
    Split,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum DiffScope {
    /// Branch diff against automatic or chosen base ref (`review.getDiffPreview` `branch-range`).
    #[default]
    Branch,
    /// Uncommitted working-tree diff (`review.getDiffPreview` `working-tree`).
    WorkingTree,
    /// Single branch commit diff (`review.getDiffPreview` with `commitSha`).
    Commit { sha: String, subject: String },
    /// Full thread checkpoint diff (`orchestration.getFullThreadDiff`).
    AllChanges,
    /// Single turn checkpoint diff (`orchestration.getTurnDiff`).
    Turn { from: i64, to: i64 },
}

impl DiffScope {
    fn label(&self) -> String {
        match self {
            Self::Branch => "Changes".to_owned(),
            Self::WorkingTree => "Uncommitted".to_owned(),
            Self::Commit { sha, subject } => {
                if subject.trim().is_empty() {
                    format!("Commit {}", &sha[..sha.len().min(7)])
                } else {
                    subject.chars().take(28).collect()
                }
            }
            Self::AllChanges => "All turns".to_owned(),
            Self::Turn { to, .. } => format!("Turn {to}"),
        }
    }

    fn is_git_scope(&self) -> bool {
        matches!(self, Self::Branch | Self::WorkingTree | Self::Commit { .. })
    }
}

/// A revision-bound pull request file shown instead of the local scopes, and its reader.
#[derive(Clone, Debug)]
struct PullRequestView {
    source: PullRequestDiffSource,
    loader: PullRequestContentsLoader,
    /// Reads and changes the file's review threads; `None` shows the diff alone.
    threads: Option<PullRequestThreadsLoader>,
}

/// Thread & git diff panel displaying changed files on the left and unified or split diff hunks on the right.
pub struct DiffPanel {
    tokens: Tokens,
    connection: Option<Connection>,
    workspace_root: Option<String>,
    thread_id: Option<String>,
    available_turns: Vec<i64>,
    /// A turn request that arrived before the panel had its thread.
    pending_focus: Option<DiffFocus>,
    /// File to select and scroll to when the next load finishes.
    pending_reveal: Option<String>,
    branch_commits: Vec<ReviewBranchCommitsResultCommitsItem>,
    available_refs: Vec<String>,
    base_ref: Option<String>,
    resolved_base_ref: Option<String>,
    resolved_head_ref: Option<String>,
    scope: DiffScope,
    /// The open menu of the bar, and its row under the keyboard.
    menu: Option<ToolbarMenu>,
    /// The focus of the open menu's trigger, when the keyboard opened it.
    menu_focus: Option<FocusHandle>,
    menu_highlight: Option<MenuTarget>,
    menu_scroll: ScrollHandle,
    ignore_whitespace: bool,
    state: DiffLoadState,
    selected_index: usize,
    view_mode: DiffViewMode,
    word_wrap: bool,
    file_tree_open: bool,
    /// The width the reader chose. A panel without room for it shows less and keeps the choice.
    file_list_width: f32,
    split_drag: Option<SplitDrag>,
    /// The panel's width at its last layout.
    panel_width: Rc<Cell<Option<f32>>>,
    /// Viewed marks per diff scope (`viewed_scope_key`): display path to the file's fingerprint
    /// when it was marked. A mark counts only while the file's diff is unchanged. Kept across
    /// refreshes and scope switches; cleared when the thread or workspace changes.
    viewed: HashMap<String, HashMap<String, u64>>,
    /// Scope key of the files now loaded; viewed marks read and write under it.
    loaded_scope_key: String,
    /// Fingerprint of each loaded file, parallel to the loaded files.
    fingerprints: Vec<u64>,
    totals: DiffTotals,
    /// The continuous diff, flattened into virtualized list rows.
    rows: Vec<DiffRow>,
    /// Header row index of each loaded file.
    file_starts: Vec<usize>,
    list_state: ListState,
    scroll_hooked: bool,
    palette: DiffPalette,
    /// Lazily computed syntax spans per file index.
    highlights: HashMap<usize, Rc<FileHighlight>>,
    generation: u64,
    /// True while this surface is the visible right-panel tab. Hidden, it loads nothing.
    active: bool,
    /// A reload was skipped while hidden; reload when shown.
    stale: bool,
    /// The pull request file on show. While set, it replaces the thread and Git scopes, which
    /// keep their state for when it closes.
    pull_request: Option<PullRequestView>,
    /// Review threads, reply drafts and in-flight changes of the pull request file, while it
    /// shows with a threads loader.
    review: Option<ReviewThreadsState>,
    /// Bumped whenever `review` is replaced, so an action begun on an earlier state, whose
    /// generations count from zero again, is never applied to a later one.
    review_epoch: u64,
    /// The reply field of each thread, created on first render. Its text mirrors the thread's
    /// draft in `review`.
    reply_inputs: HashMap<String, (Entity<InputState>, Subscription)>,
    /// Submits reviews to Orbit Hub; `None` offers drafting but refuses to submit. Set by the
    /// shell when it opens a pull request file.
    review_client: Option<PullRequestReviewClient>,
    /// The pending review of each pull request opened in this panel. Kept across file
    /// switches, revision reloads, failed submissions and Back, so no draft is lost.
    review_drafts: HashMap<PullRequestKey, ReviewDrafts>,
    /// The text field of each inline draft of the shown pull request, created on first render.
    draft_inputs: HashMap<u64, (Entity<InputState>, Subscription)>,
    /// The pull request `draft_inputs` and `summary_input` belong to.
    draft_inputs_key: Option<PullRequestKey>,
    /// The review summary field of the shown pull request.
    summary_input: Option<(Entity<InputState>, Subscription)>,
    /// A draft just started, whose field takes focus when it first renders.
    focus_draft: Option<u64>,
    /// How the pull request file resolves Cmd-hover and Cmd-click definitions; `None` offers
    /// none. Set by the shell after it opens the file, cleared when the file closes.
    definitions: Option<PullRequestDefinitions>,
    /// The symbol under a Cmd-held pointer and its lookup.
    definition_hover: Option<DefinitionHover>,
    /// Counts hover lookups, so an answer for an earlier hover never lands on a later one.
    definition_ticket: u64,
}

/// What the Diff panel asks of the shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffPanelEvent {
    /// A Cmd-click on a pull request symbol resolved, in `thread_id`'s checkout at the exact
    /// revision of the clicked side, to `location`.
    Definition {
        thread_id: String,
        location: conn_contract::source::SourceLocation,
    },
}

impl gpui_kit::EventEmitter<DiffPanelEvent> for DiffPanel {}

impl fmt::Debug for DiffPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiffPanel")
            .field("thread_id", &self.thread_id)
            .field("scope", &self.scope)
            .field("selected_index", &self.selected_index)
            .finish_non_exhaustive()
    }
}

impl DiffPanel {
    pub fn new(tokens: Tokens, connection: Option<Connection>) -> Self {
        Self {
            palette: DiffPalette::new(&tokens),
            tokens,
            connection,
            workspace_root: None,
            thread_id: None,
            available_turns: Vec::new(),
            pending_focus: None,
            pending_reveal: None,
            branch_commits: Vec::new(),
            available_refs: Vec::new(),
            base_ref: None,
            resolved_base_ref: None,
            resolved_head_ref: None,
            scope: DiffScope::Branch,
            menu: None,
            menu_focus: None,
            menu_highlight: None,
            menu_scroll: ScrollHandle::new(),
            ignore_whitespace: false,
            state: DiffLoadState::Empty,
            selected_index: 0,
            view_mode: DiffViewMode::Unified,
            word_wrap: false,
            file_tree_open: true,
            file_list_width: FILE_LIST_WIDTH_PX,
            split_drag: None,
            panel_width: Rc::new(Cell::new(None)),
            viewed: HashMap::new(),
            loaded_scope_key: String::new(),
            fingerprints: Vec::new(),
            totals: DiffTotals::default(),
            rows: Vec::new(),
            file_starts: Vec::new(),
            list_state: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX)),
            scroll_hooked: false,
            highlights: HashMap::new(),
            generation: 0,
            active: false,
            stale: false,
            pull_request: None,
            review: None,
            review_epoch: 0,
            reply_inputs: HashMap::new(),
            review_client: None,
            review_drafts: HashMap::new(),
            draft_inputs: HashMap::new(),
            draft_inputs_key: None,
            summary_input: None,
            focus_draft: None,
            definitions: None,
            definition_hover: None,
            definition_ticket: 0,
        }
    }

    pub fn set_connection(&mut self, connection: Option<Connection>, cx: &mut Context<'_, Self>) {
        self.connection = connection;
        if self.pull_request.is_some() {
            // The pull request reads through its own authorized environment; the local scopes
            // reload on the new connection when it closes.
            self.branch_commits.clear();
            self.available_refs.clear();
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.state = DiffLoadState::Empty;
        self.rebuild_rows();
        self.highlights.clear();
        self.branch_commits.clear();
        self.available_refs.clear();
        self.resolved_base_ref = None;
        self.resolved_head_ref = None;
        self.selected_index = 0;
        cx.notify();
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.palette = DiffPalette::new(&tokens);
        self.tokens = tokens;
        self.highlights.clear();
        cx.notify();
    }

    pub fn set_workspace_root(
        &mut self,
        workspace_root: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.workspace_root == workspace_root {
            return;
        }
        self.workspace_root = workspace_root;
        self.viewed.clear();
        self.loaded_scope_key.clear();
        self.branch_commits.clear();
        self.available_refs.clear();
        self.base_ref = None;
        self.resolved_base_ref = None;
        self.resolved_head_ref = None;
        self.close_menu();
        if self.pull_request.is_some() {
            // The local scopes reload when the pull request closes.
        } else if self.workspace_root.is_some() || self.thread_id.is_some() {
            self.reload(cx);
        } else {
            self.state = DiffLoadState::Empty;
            cx.notify();
        }
    }

    pub fn set_thread(&mut self, thread_id: Option<String>, cx: &mut Context<'_, Self>) {
        if self.thread_id == thread_id {
            return;
        }
        self.thread_id = thread_id;
        self.viewed.clear();
        self.loaded_scope_key.clear();
        self.available_turns.clear();
        self.scope = if self.workspace_root.is_some() {
            DiffScope::Branch
        } else {
            DiffScope::AllChanges
        };
        self.close_menu();
        self.selected_index = 0;
        self.pending_reveal = None;
        // A panel created by the click that asked for a turn gets its thread afterwards; the
        // request waits here so the scope reset above does not undo it.
        if self.thread_id.is_some()
            && let Some(focus) = self.pending_focus.take()
        {
            self.apply_focus(focus);
        }
        if self.pull_request.is_none() {
            self.reload(cx);
        }
    }

    /// Opens the diff of one turn (`to`, the checkpoint ordinal of its run), or the whole thread
    /// when the run has no ordinal, and reveals `file` once it loads. A panel not bound to its
    /// thread yet keeps the request until it is.
    pub fn open_turn_diff(
        &mut self,
        turn: Option<i64>,
        file: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        let focus = DiffFocus { turn, file };
        // An explicit turn request leaves the pull request.
        if self.pull_request.take().is_some() {
            self.drop_review();
            self.drop_definitions();
            self.loaded_scope_key.clear();
            self.state = DiffLoadState::Empty;
            self.rebuild_rows();
        }
        if self.thread_id.is_some() {
            self.apply_focus(focus);
            self.reload(cx);
        } else {
            self.pending_focus = Some(focus);
        }
    }

    fn apply_focus(&mut self, focus: DiffFocus) {
        self.scope = match focus.turn {
            Some(to) => turn_scope(to, &self.available_turns),
            None => DiffScope::AllChanges,
        };
        self.pending_reveal = focus.file;
        self.close_menu();
    }

    /// Shows one changed pull request file at its exact `(baseSha, headSha)` revision, read
    /// through `loader` from the authorized environment the caller names. It needs no thread or
    /// workspace and never provisions an instance, checkout or worktree. The local scopes keep
    /// their state and come back on [`Self::close_pull_request_diff`].
    ///
    /// # Errors
    ///
    /// Refuses a source with a missing field, an abbreviated or partial revision pair, or
    /// paths that contradict its change type. The panel is left unchanged.
    pub fn open_pull_request_diff(
        &mut self,
        source: PullRequestDiffSource,
        loader: PullRequestContentsLoader,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), InvalidPullRequestSource> {
        self.open_pull_request_review(source, loader, None, cx)
    }

    /// [`Self::open_pull_request_diff`] with the file's review threads, read and changed through
    /// `threads` once the diff has loaded. Threads sit under the exact row they name; any thread
    /// that cannot be placed exactly is listed after the file's lines.
    ///
    /// # Errors
    ///
    /// As [`Self::open_pull_request_diff`].
    pub fn open_pull_request_review(
        &mut self,
        source: PullRequestDiffSource,
        loader: PullRequestContentsLoader,
        threads: Option<PullRequestThreadsLoader>,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), InvalidPullRequestSource> {
        source.validate()?;
        // Definitions belong to the file the shell set them for; it sets them again.
        self.drop_definitions();
        if threads.is_some() {
            if self.review.is_none() {
                self.review_epoch = self.review_epoch.wrapping_add(1);
                self.review = Some(ReviewThreadsState::new(source.clone()));
            }
        } else {
            self.drop_review();
        }
        self.pull_request = Some(PullRequestView {
            source,
            loader,
            threads,
        });
        self.close_menu();
        self.pending_reveal = None;
        self.selected_index = 0;
        self.reload(cx);
        Ok(())
    }

    /// [`Self::open_pull_request_diff`] through the authorized environment's Conn Server connection.
    ///
    /// # Errors
    ///
    /// As [`Self::open_pull_request_diff`].
    pub fn open_conn_server_pull_request_diff(
        &mut self,
        source: PullRequestDiffSource,
        connection: Connection,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), InvalidPullRequestSource> {
        self.open_pull_request_review(
            source,
            PullRequestContentsLoader::conn_server(connection.clone()),
            Some(PullRequestThreadsLoader::conn_server(connection)),
            cx,
        )
    }

    /// Leaves the pull request and reloads the thread or Git scope that was on show before.
    pub fn close_pull_request_diff(&mut self, cx: &mut Context<'_, Self>) {
        if self.pull_request.take().is_none() {
            return;
        }
        self.drop_review();
        self.drop_definitions();
        self.loaded_scope_key.clear();
        self.selected_index = 0;
        self.reload(cx);
    }

    /// The pull request file on show, if any.
    #[must_use]
    pub fn pull_request_source(&self) -> Option<&PullRequestDiffSource> {
        self.pull_request.as_ref().map(|view| &view.source)
    }

    fn scope_label(&self) -> String {
        self.pull_request_source()
            .map_or_else(|| self.scope.label(), PullRequestDiffSource::label)
    }

    /// Reads the pull request file. A reply for an older generation or another comparison is
    /// dropped, so a reopened or retargeted panel never shows a stale revision.
    fn reload_pull_request(
        &mut self,
        generation: u64,
        view: PullRequestView,
        cx: &mut Context<'_, Self>,
    ) {
        let PullRequestView { source, loader, .. } = view;
        let scope_key = source.scope_key();
        // Thread results and changes begun on the previous load are stale from here on; drafts
        // of the same file stay.
        self.rebind_review(&source);
        if source.binary {
            self.install_files(vec![source.binary_file()], scope_key, None);
            self.revalidate_review_drafts();
            self.load_review_threads(cx);
            cx.notify();
            return;
        }
        self.state = DiffLoadState::Loading;
        self.rebuild_rows();
        cx.notify();
        let read = loader.read(source.input());
        cx.spawn(async move |this, cx| {
            let file = match read.await {
                Ok(contents) => {
                    let diffing = source.clone();
                    Ok(cx
                        .background_executor()
                        .spawn(async move { diffing.diff_file(&contents) })
                        .await)
                }
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |panel, cx| {
                if panel.generation != generation || panel.pull_request_source() != Some(&source) {
                    return;
                }
                match file {
                    Ok(file) => {
                        panel.install_files(vec![file], scope_key, None);
                        panel.revalidate_review_drafts();
                        panel.load_review_threads(cx);
                    }
                    Err(error) => {
                        panel.state = DiffLoadState::Error(error.to_string());
                        panel.rebuild_rows();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Display paths and `(additions, deletions)` of the loaded files, or the load error, for
    /// tests. `None` while empty or loading.
    #[doc(hidden)]
    pub fn load_summary(&self) -> Option<Result<Vec<(String, usize, usize)>, String>> {
        match &self.state {
            DiffLoadState::Loaded(files) => Some(Ok(files
                .iter()
                .map(|f| (f.display_path.clone(), f.additions, f.deletions))
                .collect())),
            DiffLoadState::Error(err) => Some(Err(err.clone())),
            _ => None,
        }
    }

    /// Scope label and the file still waiting to be revealed, for tests.
    #[doc(hidden)]
    pub fn focus_state(&self) -> (String, Option<String>) {
        (self.scope_label(), self.pending_reveal.clone())
    }

    /// Shows freshly loaded files. `keep_selected` is the display path to stay on after a refresh.
    fn install_files(
        &mut self,
        files: Vec<DiffFile>,
        scope_key: String,
        keep_selected: Option<String>,
    ) {
        self.fingerprints = files.iter().map(file_fingerprint).collect();
        self.totals = DiffTotals::of(&files);
        let revealed = self
            .pending_reveal
            .take()
            .and_then(|path| find_file_for_path(&files, &path));
        self.selected_index = revealed
            .or_else(|| {
                keep_selected
                    .and_then(|path| files.iter().position(|file| file.display_path == path))
            })
            .unwrap_or(0);
        self.loaded_scope_key = scope_key;
        self.highlights.clear();
        self.state = DiffLoadState::Loaded(Rc::from(files));
        self.rebuild_rows();
        if self.selected_index > 0 {
            self.scroll_to_file(self.selected_index);
        }
    }

    /// Rebuilds the list rows for the loaded files and view mode, and resets the list to the top.
    fn rebuild_rows(&mut self) {
        let threads = self.review.as_ref().map(ReviewThreadsState::load_state);
        let extras = self.review_row_extras();
        let (rows, starts) = match &self.state {
            DiffLoadState::Loaded(files) => {
                build_rows_with_threads(files, self.view_mode, threads, &extras)
            }
            _ => (Vec::new(), Vec::new()),
        };
        self.list_state
            .reset_with_uniform_height(rows.len(), px(UI_LINE_HEIGHT_PX));
        self.rows = rows;
        self.file_starts = starts;
    }

    fn scroll_to_file(&self, file: usize) {
        if let Some(&row) = self.file_starts.get(file) {
            self.list_state.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.0),
            });
        }
    }

    /// Selects a file in the tree and scrolls the continuous diff to its header.
    fn select_file(&mut self, file: usize, cx: &mut Context<'_, Self>) {
        self.selected_index = file;
        self.scroll_to_file(file);
        cx.notify();
    }

    /// The file whose section holds the top of the viewport.
    fn top_file(&self) -> Option<usize> {
        if self.file_starts.is_empty() {
            return None;
        }
        let top = self.list_state.logical_scroll_top();
        Some(file_for_row(&self.file_starts, top.item_ix))
    }

    /// Whether any of `file` is in the viewport, as last laid out.
    fn is_file_in_sight(&self, file: usize) -> bool {
        match (self.top_file(), self.file_starts.get(file)) {
            (Some(top), Some(_)) if file == top => true,
            (Some(top), Some(&start)) if file > top => self
                .list_state
                .bounds_for_item(start)
                .is_some_and(|header| header.top() < self.list_state.viewport_bounds().bottom()),
            _ => false,
        }
    }

    /// Moves the tree selection to the file under the viewport top after the reader scrolls.
    fn sync_selection_with_scroll(&mut self) {
        let Some(mut file) = self.top_file() else {
            return;
        };
        // At the end the last short files cannot reach the top; keep a selection still in view.
        if self.list_state.is_scrolled_to_end() == Some(true)
            && self.selected_index >= file
            && self.selected_index < self.file_starts.len()
        {
            file = self.selected_index;
        }
        self.selected_index = file;
    }

    fn toggle_view_mode(&mut self, cx: &mut Context<'_, Self>) {
        // The other view has other rows. The reader stays on the chosen file while it is in sight,
        // and otherwise on the one at the top.
        let keep = if self.is_file_in_sight(self.selected_index) {
            Some(self.selected_index)
        } else {
            self.top_file()
        };
        self.view_mode = match self.view_mode {
            DiffViewMode::Unified => DiffViewMode::Split,
            DiffViewMode::Split => DiffViewMode::Unified,
        };
        self.rebuild_rows();
        if let Some(file) = keep {
            self.selected_index = file;
            self.scroll_to_file(file);
        }
        cx.notify();
    }

    fn toggle_word_wrap(&mut self, cx: &mut Context<'_, Self>) {
        self.word_wrap = !self.word_wrap;
        // Wrapping changes row heights.
        self.list_state.remeasure();
        cx.notify();
    }

    fn is_viewed(&self, index: usize, file: &DiffFile) -> bool {
        self.viewed
            .get(&self.loaded_scope_key)
            .and_then(|marks| marks.get(&file.display_path))
            .zip(self.fingerprints.get(index))
            .is_some_and(|(marked, current)| marked == current)
    }

    fn toggle_viewed(&mut self, index: usize) {
        let DiffLoadState::Loaded(files) = &self.state else {
            return;
        };
        let (Some(file), Some(&fingerprint)) = (files.get(index), self.fingerprints.get(index))
        else {
            return;
        };
        let path = file.display_path.clone();
        let marks = self
            .viewed
            .entry(self.loaded_scope_key.clone())
            .or_default();
        if marks.get(&path) == Some(&fingerprint) {
            marks.remove(&path);
        } else {
            marks.insert(path, fingerprint);
        }
    }

    /// Syntax spans for one file, computed on first use so a long thread does not highlight
    /// files the reader never scrolls to.
    fn highlight_for(&mut self, index: usize, file: &DiffFile) -> Rc<FileHighlight> {
        if let Some(found) = self.highlights.get(&index) {
            return Rc::clone(found);
        }
        let highlight = Rc::new(FileHighlight::new(file, &self.tokens));
        self.highlights.insert(index, Rc::clone(&highlight));
        highlight
    }

    /// Wheel scrolling moves the sticky header and the tree selection, so the list reports it.
    fn ensure_scroll_handler(&mut self, cx: &mut Context<'_, Self>) {
        if self.scroll_hooked {
            return;
        }
        self.scroll_hooked = true;
        let weak = cx.weak_entity();
        self.list_state.set_scroll_handler(move |_, _, cx| {
            let weak = weak.clone();
            // GPUI holds the list borrow while it dispatches scroll callbacks; update after.
            cx.defer(move |cx| {
                let _ = weak.update(cx, |panel, cx| {
                    panel.sync_selection_with_scroll();
                    cx.notify();
                });
            });
        });
    }

    fn load_refs_if_needed(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(conn), Some(cwd)) = (self.connection.clone(), self.workspace_root.clone()) else {
            return;
        };
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let input = VcsListRefsInput {
                cwd,
                query: None,
                cursor: None,
                include_matching_remote_refs: Some(true),
                ref_kind: None,
                refresh: None,
                limit: Some(60),
            };
            let result = conn
                .call::<VcsListRefsInput, VcsListRefsResult>("vcs.listRefs", &input)
                .await;
            if let Ok(resp) = result {
                let names: Vec<String> = resp.refs.into_iter().map(|r| r.name).collect();
                let _ = this.update(cx, |panel, cx| {
                    if panel.generation == generation {
                        panel.available_refs = names;
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Shows or hides this surface. A reload skipped while hidden runs on show, as Conn mounts
    /// the diff panel (and runs its git and checkpoint queries) only while its tab is visible.
    pub fn set_active(&mut self, active: bool, cx: &mut Context<'_, Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active && self.stale {
            self.reload(cx);
        }
    }

    pub fn reload(&mut self, cx: &mut Context<'_, Self>) {
        self.generation = self.generation.wrapping_add(1);
        self.definition_hover = None;
        let generation = self.generation;
        if !self.active {
            self.stale = true;
            return;
        }
        self.stale = false;

        // A pull request reads through its own environment, with no thread or workspace.
        if let Some(view) = self.pull_request.clone() {
            self.reload_pull_request(generation, view, cx);
            return;
        }

        let Some(conn) = self.connection.clone() else {
            self.state = DiffLoadState::Error("Not connected to server.".to_owned());
            cx.notify();
            return;
        };
        if self.thread_id.is_none() && self.workspace_root.is_none() {
            self.state = DiffLoadState::Empty;
            cx.notify();
            return;
        }

        let thread_id = self.thread_id.clone();
        let workspace_root = self.workspace_root.clone();
        let base_ref = self.base_ref.clone();
        let ignore_whitespace = self.ignore_whitespace;
        let scope = if workspace_root.is_none() && self.scope.is_git_scope() {
            DiffScope::AllChanges
        } else {
            self.scope.clone()
        };
        let selected = self.selected_file();
        self.state = DiffLoadState::Loading;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let discovered_turns = match &thread_id {
                Some(tid) => resolve_checkpoint_turns(&conn, tid).await,
                None => Ok(Vec::new()),
            };
            let turns_for_ui = discovered_turns.as_ref().cloned().unwrap_or_default();
            let requested = scope;
            let scope = request_scope(&requested, &turns_for_ui);

            let commits_for_ui = match &workspace_root {
                Some(cwd) => {
                    let input = ReviewBranchCommitsInput {
                        cwd: cwd.clone(),
                        base_ref: base_ref.clone(),
                    };
                    conn.call::<ReviewBranchCommitsInput, ReviewBranchCommitsResult>(
                        "review.getBranchCommits",
                        &input,
                    )
                    .await
                    .map(|r| r.commits)
                    .unwrap_or_default()
                }
                None => Vec::new(),
            };

            let mut resolved_base: Option<String> = None;
            let mut resolved_head: Option<String> = None;

            let result = match scope {
                DiffScope::Branch | DiffScope::WorkingTree | DiffScope::Commit { .. } => {
                    match workspace_root {
                        None => Ok(Vec::new()),
                        Some(cwd) => {
                            let (source_kind, commit_sha, wanted_kind) = match &scope {
                                DiffScope::WorkingTree => (
                                    Some(ReviewDiffPreviewInputSourceKind::WorkingTree),
                                    None,
                                    ReviewDiffPreviewSourceKind::WorkingTree,
                                ),
                                DiffScope::Commit { sha, .. } => (
                                    None,
                                    Some(sha.clone()),
                                    ReviewDiffPreviewSourceKind::Commit,
                                ),
                                _ => (
                                    Some(ReviewDiffPreviewInputSourceKind::BranchRange),
                                    None,
                                    ReviewDiffPreviewSourceKind::BranchRange,
                                ),
                            };
                            let input = ReviewDiffPreviewInput {
                                cwd,
                                base_ref: if matches!(scope, DiffScope::WorkingTree) {
                                    None
                                } else {
                                    base_ref.clone()
                                },
                                commit_sha,
                                ignore_whitespace: Some(ignore_whitespace),
                                source_kind,
                                tracked_only: None,
                                metadata_only: None,
                                file: None,
                            };
                            match conn
                                .call::<ReviewDiffPreviewInput, ReviewDiffPreviewResult>(
                                    "review.getDiffPreview",
                                    &input,
                                )
                                .await
                            {
                                Ok(preview) => {
                                    let matched = preview
                                        .sources
                                        .iter()
                                        .find(|s| s.kind == wanted_kind)
                                        .or_else(|| preview.sources.first());
                                    if let Some(src) = matched {
                                        resolved_base = src.base_ref.clone();
                                        resolved_head = src.head_ref.clone();
                                        Ok(parse_unified_diff(&src.diff))
                                    } else {
                                        Ok(Vec::new())
                                    }
                                }
                                Err(err) => Err(err.to_string()),
                            }
                        }
                    }
                }
                DiffScope::AllChanges => match thread_id {
                    None => Ok(Vec::new()),
                    Some(thread_id) => {
                        let to_turn_count =
                            discovered_turns.map(|v| v.last().copied().unwrap_or(0));
                        match to_turn_count {
                            Ok(0) => Ok(Vec::new()),
                            Ok(to_turn_count) => {
                                let payload = OrchestrationGetFullThreadDiffInput {
                                    thread_id,
                                    to_turn_count,
                                    ignore_whitespace: Some(ignore_whitespace),
                                };
                                conn.call::<get_full_thread_diff::Payload, get_full_thread_diff::Success>(
                                    "orchestration.getFullThreadDiff",
                                    &payload,
                                )
                                .await
                                .map(|resp| parse_unified_diff(&resp.diff))
                                .map_err(|e| e.to_string())
                            }
                            Err(err) => Err(err),
                        }
                    }
                },
                DiffScope::Turn { from, to } => match thread_id {
                    None => Ok(Vec::new()),
                    Some(thread_id) => {
                        let payload = OrchestrationGetTurnDiffInput {
                            from_turn_count: from,
                            to_turn_count: to,
                            thread_id,
                            ignore_whitespace: Some(ignore_whitespace),
                        };
                        conn.call::<get_turn_diff::Payload, get_turn_diff::Success>(
                            "orchestration.getTurnDiff",
                            &payload,
                        )
                        .await
                        .map(|resp| parse_unified_diff(&resp.diff))
                        .map_err(|e| e.to_string())
                    }
                },
            };

            let _ = this.update(cx, |panel, cx| {
                if panel.generation != generation {
                    return;
                }
                panel.finish_load(LoadedScope {
                    requested,
                    scope,
                    base_ref,
                    resolved_base_ref: resolved_base,
                    resolved_head_ref: resolved_head,
                    turns: turns_for_ui,
                    commits: commits_for_ui,
                    selected,
                    files: result,
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// The chosen file's path and the key of the diff it is in.
    fn selected_file(&self) -> Option<(String, String)> {
        let DiffLoadState::Loaded(files) = &self.state else {
            return None;
        };
        files
            .get(self.selected_index)
            .map(|file| (file.display_path.clone(), self.loaded_scope_key.clone()))
    }

    /// Shows what a read brought. Only now is the automatic base known, and with it which marks
    /// belong to the diff.
    fn finish_load(&mut self, loaded: LoadedScope) {
        let scope_key = viewed_scope_key(
            &loaded.scope,
            loaded.base_ref.as_deref(),
            loaded.resolved_base_ref.as_deref(),
        );
        if !loaded.turns.is_empty() {
            self.available_turns = loaded.turns;
        }
        if self.scope == loaded.requested {
            self.scope = loaded.scope;
        }
        self.branch_commits = loaded.commits;
        self.resolved_base_ref = loaded.resolved_base_ref;
        self.resolved_head_ref = loaded.resolved_head_ref;
        match loaded.files {
            Ok(files) => {
                // A refresh of the same scope keeps the reader on the same file.
                let keep_selected = loaded
                    .selected
                    .filter(|(_, key)| is_same_choice(key, &scope_key))
                    .map(|(path, _)| path);
                self.install_files(files, scope_key, keep_selected);
            }
            Err(err) => {
                self.pending_reveal = None;
                self.state = DiffLoadState::Error(err);
                self.rebuild_rows();
            }
        }
    }

    /// The changed files. Only the rows in sight are built, so a large change scrolls like a
    /// small one.
    fn render_file_list(&self, files: &[DiffFile], cx: &mut Context<'_, Self>) -> AnyElement {
        let half_gap = FILE_ROW_GAP_PX / 2.0;
        let rows = uniform_list(
            "diff-files-scroll",
            files.len(),
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                let DiffLoadState::Loaded(files) = &this.state else {
                    return Vec::new();
                };
                let files = Rc::clone(files);
                range
                    .filter_map(|index| {
                        Some(this.render_file_row(index, files.get(index)?, files.len(), cx))
                    })
                    .collect()
            }),
        )
        .size_full()
        .px(px(chrome::BAR_INSET_PX))
        .pt(px(chrome::BAR_INSET_PX - half_gap));
        div()
            .id("diff-files")
            .a11y_group("panel.diff.files", "Changed files")
            .test_support()
            .w(px(self.file_list_width))
            .when(
                PanelFit::of(self.panel_width.get()) == PanelFit::Narrow,
                |el| el.max_w(relative(FILE_LIST_NARROW_SHARE)),
            )
            .h_full()
            .pb(px(chrome::CARD_LIST_CLEAR_PX - half_gap))
            // It gives way to the diff's own minimum, not to what the diff holds.
            .min_w_0()
            .flex_shrink_1()
            .child(rows)
            .into_any_element()
    }

    fn render_file_row(
        &self,
        index: usize,
        file: &DiffFile,
        count: usize,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let selected = index == self.selected_index;
        let selected_bg = chrome::selected_fill(tokens);
        let hover_bg = chrome::hover_fill(tokens);
        let icon = file_icons::file_icon(&file.display_path, tokens.appearance);
        let id = SharedString::from(format!("diff-file-{index}"));
        div()
            .id(id.clone())
            .a11y_button(
                format!("panel.diff.file.{index}"),
                file.display_path.clone(),
            )
            .aria_selected(selected)
            .aria_position_in_set(index + 1)
            .aria_size_of_set(count)
            .test_support()
            .group(id.clone())
            .w_full()
            .py(px(FILE_ROW_GAP_PX / 2.0))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.select_file(index, cx)),
            )
            .child(
                h_flex()
                    .w_full()
                    .h(px(chrome::BAR_CONTROL_PX))
                    .px(px(10.0))
                    .gap(px(6.0))
                    .rounded(px(chrome::BAR_CONTROL_RADIUS_PX))
                    .map(|el| {
                        if selected {
                            el.bg(selected_bg)
                        } else {
                            el.group_hover(id, move |s| s.bg(hover_bg))
                        }
                    })
                    .child(file_icons::icon_img(icon.asset, FILE_ICON_PX))
                    .child(
                        div()
                            .id(SharedString::from(format!("diff-file-path-{index}")))
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(UI_TEXT_PX))
                            .line_height(px(UI_LINE_HEIGHT_PX))
                            .text_color(self.palette.ui_fg)
                            .child(file.display_path.clone()),
                    )
                    .child(counts(file.additions, file.deletions, 4.0, &self.palette)),
            )
            .into_any_element()
    }

    /// One file's header: type icon, path, counts and the viewed checkbox. `sticky` draws the copy
    /// pinned over the list; the in-list copy scrolls away with its file.
    fn render_file_header(
        &self,
        index: usize,
        file: &DiffFile,
        sticky: bool,
        cx: &Context<'_, Self>,
    ) -> AnyElement {
        let pal = self.palette;
        let header_kind = if sticky {
            "sticky-header"
        } else {
            "file-header"
        };
        let viewed_kind = if sticky { "sticky-viewed" } else { "viewed" };
        let header_icon = file_icons::file_icon(&file.display_path, self.tokens.appearance);

        // The lab's soft checkbox: 14px, and what reacts is the 28px around it. Its middle is
        // under that of the bar's last button.
        let viewed = self.is_viewed(index, file);
        let ink = to_hsla(self.tokens.foreground);
        let ink_hover = to_hsla(color_mix_oklab(
            self.tokens.foreground,
            0.85,
            chrome::card_solid_fill(&self.tokens),
        ));
        let hover_bg = chrome::hover_fill(&self.tokens);
        let hit_id = SharedString::from(format!("diff-{viewed_kind}-{index}"));
        let checkbox = div()
            .id(SharedString::from(format!(
                "diff-{viewed_kind}-box-{index}"
            )))
            .test_support()
            .flex()
            .items_center()
            .justify_center()
            .size(px(VIEWED_BOX_PX))
            .rounded(px(5.0))
            .map(|el| {
                if viewed {
                    el.bg(ink)
                        .group_hover(hit_id.clone(), move |s| s.bg(ink_hover))
                        .child(superhero_icon(
                            "superhero/check.svg",
                            12.0,
                            to_hsla(chrome::card_solid_fill(&self.tokens)),
                        ))
                } else {
                    el.border_1()
                        .border_color(checkbox_line(&self.tokens))
                        .group_hover(hit_id.clone(), move |s| s.border_color(ink).bg(hover_bg))
                }
            });
        let viewed_checkbox = div()
            .id(hit_id.clone())
            .a11y_button(
                format!("panel.diff.{viewed_kind}.{index}"),
                format!(
                    "Mark {} as {}",
                    file.display_path,
                    if viewed { "unviewed" } else { "viewed" }
                ),
            )
            .test_support()
            .group(hit_id)
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .size(px(chrome::BAR_CONTROL_PX))
            // The 8px of the header's gap are to the box, not to what reacts around it.
            .ml(px((VIEWED_BOX_PX - chrome::BAR_CONTROL_PX) / 2.0))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_viewed(index);
                cx.notify();
            }))
            .child(checkbox);

        h_flex()
            .id(SharedString::from(format!("diff-{header_kind}-{index}")))
            .a11y_group(
                format!("panel.diff.{header_kind}.{index}"),
                file.display_path.clone(),
            )
            .test_support()
            .w_full()
            .h(px(FILE_HEADER_HEIGHT_PX))
            .flex_shrink_0()
            .pt(px(FILE_HEADER_PAD_TOP_PX))
            .pl(px(12.0))
            .pr(px(chrome::BAR_INSET_PX))
            .gap(px(8.0))
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(pal.divider)
            // It lies over its file's rows and, just after it is pinned, over the header in the
            // list: a press on it reaches nothing below, and the wheel still scrolls the diff.
            .when(sticky, |el| el.bg(pal.card_bg).block_mouse_except_scroll())
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(6.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.selected_index = index;
                            cx.notify();
                        }),
                    )
                    .child(file_icons::icon_img(header_icon.asset, FILE_ICON_PX))
                    .child(
                        div()
                            .id(SharedString::from(format!("diff-{header_kind}-path-{index}")))
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(UI_TEXT_PX))
                            .line_height(px(UI_LINE_HEIGHT_PX))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(pal.ui_fg)
                            .child(file.display_path.clone()),
                    ),
            )
            // The checkbox stays whole beside counts of any length.
            .child(
                h_flex()
                    .min_w_0()
                    .flex_shrink_1()
                    .overflow_hidden()
                    .child(change_counts(file.additions, file.deletions, &pal)),
            )
            .child(viewed_checkbox)
            .into_any_element()
    }

    /// The header pinned over the top of the list, or `None` while the file's own header is at the
    /// top. The next file's header pushes it up as they meet, so one 1px line separates them.
    fn render_sticky_header(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let DiffLoadState::Loaded(files) = &self.state else {
            return None;
        };
        let (file, offset) = self.pinned_header()?;
        let header = self.render_file_header(file, files.get(file)?, true, cx);
        Some(
            div()
                .absolute()
                .top(px(offset))
                .left_0()
                .right_0()
                .child(header)
                .into_any_element(),
        )
    }

    /// The file whose header is pinned, and how far it has moved up.
    fn pinned_header(&self) -> Option<(usize, f32)> {
        let file = self.top_file()?;
        let header_row = *self.file_starts.get(file)?;
        let top = self.list_state.logical_scroll_top();
        if top.item_ix == header_row && top.offset_in_item <= px(0.0) {
            return None;
        }
        let viewport_top = self.list_state.viewport_bounds().top();
        let offset = self
            .file_starts
            .get(file + 1)
            .and_then(|&next| self.list_state.bounds_for_item(next))
            .map_or(0.0, |bounds| {
                sticky_push(f32::from(bounds.top() - viewport_top))
            });
        Some((file, offset))
    }

    /// One virtualized row of the continuous diff.
    fn render_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let Some(row) = self.rows.get(ix).copied() else {
            return div().into_any_element();
        };
        let DiffLoadState::Loaded(files) = &self.state else {
            return div().into_any_element();
        };
        let files = Rc::clone(files);
        let pal = self.palette;
        let mono = SharedString::from(cx.theme().mono_font_family.to_string());

        match row {
            DiffRow::Header { file } => files.get(file).map_or_else(
                || div().into_any_element(),
                |diff_file| self.render_file_header(file, diff_file, false, cx),
            ),
            DiffRow::Notice { kind, .. } => div()
                .w_full()
                .px(px(16.0))
                .py(px(12.0))
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(pal.muted)
                .child(match kind {
                    NoticeKind::Binary => "Binary file changed.",
                    NoticeKind::NoLines => "No textual diff lines.",
                })
                .into_any_element(),
            DiffRow::Hunk { file, hunk } => {
                let header = files
                    .get(file)
                    .and_then(|f| f.hunks.get(hunk))
                    .map(|h| h.header.clone())
                    .unwrap_or_default();
                hunk_header_row(header, hunk > 0, &pal, &mono, RowShape::PANEL)
            }
            DiffRow::Line { file, hunk, line } => {
                let Some(diff_file) = files.get(file) else {
                    return div().into_any_element();
                };
                let Some(diff_line) = diff_file.hunks.get(hunk).and_then(|h| h.lines.get(line))
                else {
                    return div().into_any_element();
                };
                let highlight = self.highlight_for(file, diff_file);
                let spans = highlight.spans(hunk, line);
                // A unified row reads as the head: context rows take the right side.
                let cell = CodeCell::new(file, hunk, line, ReviewSide::Right);
                let code = self.code_text(cell, diff_line, spans, cx);
                // A removed row's line is on the base side; any other row reads as the head.
                let side = if diff_line.kind == DiffLineKind::Removed {
                    ReviewSide::Left
                } else {
                    ReviewSide::Right
                };
                let comment = self.gutter_comment(file, hunk, line, side, cx);
                unified_line_row_with(
                    diff_line,
                    code,
                    &pal,
                    &mono,
                    self.word_wrap,
                    RowShape::PANEL,
                    comment,
                )
            }
            DiffRow::Split {
                file,
                hunk,
                left,
                right,
            } => {
                let Some(diff_file) = files.get(file) else {
                    return div().into_any_element();
                };
                let Some(diff_hunk) = diff_file.hunks.get(hunk) else {
                    return div().into_any_element();
                };
                let highlight = self.highlight_for(file, diff_file);
                let word_wrap = self.word_wrap;
                let mut side = |idx: Option<usize>, review_side: ReviewSide| {
                    let Some((i, line)) =
                        idx.and_then(|i| diff_hunk.lines.get(i).map(|line| (i, line)))
                    else {
                        return split_side_with(None, &pal, &mono, word_wrap, None);
                    };
                    let spans = highlight.spans(hunk, i);
                    let cell = CodeCell::new(file, hunk, i, review_side);
                    let code = self.code_text(cell, line, spans, cx);
                    let comment = self.gutter_comment(file, hunk, i, review_side, cx);
                    split_side_with(Some((line, code)), &pal, &mono, word_wrap, comment)
                };
                let left = side(left, ReviewSide::Left);
                let right = side(right, ReviewSide::Right);
                h_flex()
                    .w_full()
                    .items_stretch()
                    .child(left)
                    .child(div().w(px(1.0)).flex_shrink_0().bg(pal.divider))
                    .child(right)
                    .into_any_element()
            }
            DiffRow::Thread { slot, .. } => self.render_thread_row(slot, &pal, window, cx),
            DiffRow::ThreadsStatus { .. } => self.render_threads_status(&pal, cx),
            DiffRow::Draft { id, .. } => self.render_draft_row(id, &pal, window, cx),
            DiffRow::Review { .. } => self.render_review_card(&pal, window, cx),
            DiffRow::FileEnd { file } => {
                let last = file + 1 >= files.len();
                div()
                    .w_full()
                    .h(px(FILE_END_GAP_PX + if last { 0.0 } else { HEADER_LINE_PX }))
                    .when(!last, |el| el.border_b_1().border_color(pal.divider))
                    .into_any_element()
            }
            DiffRow::Tail => div().w_full().h(px(LIST_TAIL_PX)).into_any_element(),
        }
    }

    /// Records the panel's width. What the width leaves out is chosen before it is known, so
    /// crossing a breakpoint draws the panel once more.
    fn measure_width(&self, cx: &Context<'_, Self>) -> impl IntoElement + use<> {
        let measured = Rc::clone(&self.panel_width);
        let panel = cx.weak_entity();
        canvas(
            move |bounds, _, cx| {
                let width = Some(f32::from(bounds.size.width));
                let before = measured.replace(width);
                if PanelFit::of(before) != PanelFit::of(width) {
                    cx.defer(move |cx| {
                        let _ = panel.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full()
    }

    /// The continuous multi-file diff: a virtualized list with the sticky header over it.
    fn render_diff_view(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let list_state = self.list_state.clone();
        let virtual_list = list(
            list_state.clone(),
            cx.processor(|this, ix: usize, window, cx| this.render_row(ix, window, cx)),
        )
        .size_full()
        .min_h_0();
        let sticky = self.render_sticky_header(cx);
        // A scroll to one of the last files stops at the diff's end, which only the layout knows:
        // another file is at the top then, and its header is still to be pinned.
        let pinned = self.pinned_header();
        let panel = cx.weak_entity();
        let settle = canvas(
            move |_, _, cx| {
                let moved = panel.read_with(cx, |panel, _| panel.pinned_header() != pinned);
                if moved.unwrap_or(false) {
                    cx.defer(move |cx| {
                        let _ = panel.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_0();

        v_flex()
            .flex_1()
            .min_w(px(match PanelFit::of(self.panel_width.get()) {
                PanelFit::Narrow => 0.0,
                _ => DIFF_BODY_MIN_WIDTH_PX,
            }))
            .h_full()
            .child(
                div()
                    .id("diff-body-scroll")
                    .a11y_group("panel.diff.body", "Diff content")
                    .test_support()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .mb(px(conn_ui::chrome::CARD_BOTTOM_CLEAR_PX))
                    .overflow_hidden()
                    .child(virtual_list)
                    .child(settle)
                    .when_some(sticky, |el, header| el.child(header))
                    .child(
                        div()
                            .absolute()
                            .top(px(FILE_HEADER_HEIGHT_PX))
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .vertical_scrollbar(&ScrollbarUnderHeader(list_state)),
                    ),
            )
            .into_any_element()
    }
}

impl Render for DiffPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.ensure_scroll_handler(cx);
        self.close_menu_without_focus(window);
        let divider = chrome::bar_line(&self.tokens);
        let muted = to_hsla(self.tokens.muted_foreground);

        let content = match &self.state {
            DiffLoadState::Empty => v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .child(muted_text("Select a thread to view its diff.", muted))
                .into_any_element(),
            DiffLoadState::Loading => v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .child(muted_text("Loading diff…", muted))
                .into_any_element(),
            DiffLoadState::Error(err) => v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .px(px(16.0))
                .child(muted_text(&format!("Could not load diff: {err}"), muted))
                .into_any_element(),
            DiffLoadState::Loaded(files) if files.is_empty() => v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .child(muted_text(
                    if self.pull_request.is_some() {
                        "No changes in this file."
                    } else {
                        "No changes in this thread."
                    },
                    muted,
                ))
                .into_any_element(),
            DiffLoadState::Loaded(files) => {
                let mut split = h_flex().flex_1().min_h_0().w_full();
                if self.file_tree_open {
                    let split_handle = div()
                        .id("diff-split-handle")
                        .a11y_group("panel.diff.split-handle", "Resize diff panes")
                        .test_support()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(-3.0))
                        .w(px(7.0))
                        .cursor(CursorStyle::ResizeLeftRight)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if event.click_count >= 2 {
                                    this.file_list_width = FILE_LIST_WIDTH_PX;
                                    this.split_drag = None;
                                } else {
                                    let cap = file_list_cap(this.panel_width.get());
                                    this.split_drag = Some(SplitDrag {
                                        from_x: f32::from(event.position.x),
                                        shown: this.file_list_width.min(cap),
                                        preferred: this.file_list_width,
                                    });
                                }
                                cx.notify();
                            }),
                        );
                    split = split
                        .child(self.render_file_list(files, cx))
                        // Vertical divider meeting the horizontal toolbar divider in a clean T,
                        // with a 7px drag target (double-click resets width).
                        .child(
                            div()
                                .relative()
                                .w(px(SPLIT_LINE_PX))
                                .h_full()
                                .flex_shrink_0()
                                .bg(divider)
                                .child(split_handle),
                        );
                }
                split.child(self.render_diff_view(cx)).into_any_element()
            }
        };

        v_flex()
            .size_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.menu.is_some() {
                        this.close_menu();
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some(drag) = this.split_drag {
                    let next = drag.width_at(
                        f32::from(event.position.x),
                        file_list_cap(this.panel_width.get()),
                    );
                    if (next - this.file_list_width).abs() > 0.5 {
                        this.file_list_width = next;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| {
                    if this.split_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .relative()
            .child(self.measure_width(cx))
            // The bar's own line runs across both columns.
            .child(self.render_toolbar(cx))
            .child(content)
    }
}

fn muted_text(text: &str, color: gpui_kit::Hsla) -> impl IntoElement {
    div()
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .text_color(color)
        .child(text.to_owned())
}

/// A file's `+added -removed` counts; a zero count is left out.
pub fn change_counts(additions: usize, deletions: usize, pal: &DiffPalette) -> AnyElement {
    counts(additions, deletions, 6.0, pal)
}

/// The line of an empty checkbox: halfway between muted text and a container's own line.
fn checkbox_line(tokens: &Tokens) -> Hsla {
    let line = match tokens.appearance {
        Appearance::Dark => Rgba::new(1.0, 1.0, 1.0, 0.08),
        Appearance::Light => Rgba::new(0.0, 0.0, 0.0, 0.13),
    };
    to_hsla(color_mix_srgb(tokens.muted_foreground, 0.5, line))
}

/// [`change_counts`] with `gap` between the two.
fn counts(additions: usize, deletions: usize, gap: f32, pal: &DiffPalette) -> AnyElement {
    h_flex()
        .flex_shrink_0()
        .gap(px(gap))
        .font_features(chrome::tabular_numbers())
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .when(additions > 0, |el| {
            el.child(div().text_color(pal.added).child(format!("+{additions}")))
        })
        .when(deletions > 0, |el| {
            el.child(div().text_color(pal.removed).child(format!("-{deletions}")))
        })
        .into_any_element()
}

/// The shape of a drawn row: its line, and the corners of its fills at its top and its bottom.
/// GPUI clips to rectangles, so in a card with round corners the first and the last row have them.
#[derive(Clone, Copy, Debug)]
pub struct RowShape {
    pub line_px: f32,
    pub top_radius_px: f32,
    pub bottom_radius_px: f32,
}

impl RowShape {
    /// A row of the Diff panel, which is square.
    const PANEL: Self = Self {
        line_px: UI_LINE_HEIGHT_PX,
        top_radius_px: 0.0,
        bottom_radius_px: 0.0,
    };
}

/// A hunk's `@@ -a,b +c,d @@` row as written. Every hunk after a file's first
/// has a line above.
pub fn hunk_header_row(
    header: impl Into<SharedString>,
    after_another: bool,
    pal: &DiffPalette,
    mono: &SharedString,
    shape: RowShape,
) -> AnyElement {
    div()
        .w_full()
        .rounded_t(px(shape.top_radius_px))
        .rounded_b(px(shape.bottom_radius_px))
        .px(px(12.0))
        .py(px(3.0))
        .bg(pal.separator_bg)
        .when(after_another, |el| {
            el.border_t_1().border_color(pal.divider)
        })
        .border_b_1()
        .border_color(pal.divider)
        .font_family(mono.clone())
        .text_size(px(UI_TEXT_PX))
        .line_height(px(shape.line_px))
        .text_color(pal.muted)
        .child(header.into())
        .into_any_element()
}

/// One unified diff line: old and new line numbers, change sign and syntax-colored text.
pub fn unified_line_row(
    line: &DiffLine,
    spans: Option<&[HighlightSpan]>,
    pal: &DiffPalette,
    mono: &SharedString,
    word_wrap: bool,
    shape: RowShape,
) -> AnyElement {
    let code = styled_diff_line(&line.text, spans).into_any_element();
    unified_line_row_with(line, code, pal, mono, word_wrap, shape, None)
}

/// A line-number gutter that starts an inline review comment on its line when clicked.
pub(crate) struct GutterComment {
    pub(crate) ax: String,
    pub(crate) label: String,
    pub(crate) on_click: Box<dyn Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App)>,
}

impl GutterComment {
    /// `gutter`, clickable when `comment` is set.
    fn attach(gutter: gpui_kit::Div, comment: Option<Self>, pal: &DiffPalette) -> AnyElement {
        let Some(comment) = comment else {
            return gutter.into_any_element();
        };
        let hover_bg = pal.separator_bg;
        gutter
            .id(SharedString::from(comment.ax.clone()))
            .a11y_button(comment.ax, comment.label)
            .test_support()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(comment.on_click)
            .into_any_element()
    }
}

/// [`unified_line_row`] with its code already built.
fn unified_line_row_with(
    line: &DiffLine,
    code: AnyElement,
    pal: &DiffPalette,
    mono: &SharedString,
    word_wrap: bool,
    shape: RowShape,
    comment: Option<GutterComment>,
) -> AnyElement {
    let (row_bg, gutter_bg, sign, sign_color) = match line.kind {
        DiffLineKind::Added => (
            Some(pal.added_bg),
            Some(pal.added_gutter_bg),
            "+",
            pal.added,
        ),
        DiffLineKind::Removed => (
            Some(pal.removed_bg),
            Some(pal.removed_gutter_bg),
            "-",
            pal.removed,
        ),
        DiffLineKind::Context => (None, None, " ", pal.muted),
    };
    let old_no = line.old_line.map_or_else(String::new, |n| n.to_string());
    let new_no = line.new_line.map_or_else(String::new, |n| n.to_string());

    let gutter = h_flex()
        .flex_shrink_0()
        .items_start()
        .rounded_tl(px(shape.top_radius_px))
        .rounded_bl(px(shape.bottom_radius_px))
        .border_r_1()
        .border_color(pal.divider)
        .when_some(gutter_bg, |el, bg| el.bg(bg))
        .child(
            div()
                .w(px(36.0))
                .flex_shrink_0()
                .pr(px(6.0))
                .text_right()
                .text_color(pal.gutter_fg)
                .child(old_no),
        )
        .child(
            div()
                .w(px(36.0))
                .flex_shrink_0()
                .pr(px(8.0))
                .text_right()
                .text_color(pal.gutter_fg)
                .child(new_no),
        );
    let gutter = GutterComment::attach(gutter, comment, pal);

    let mut row = h_flex()
        .w_full()
        .rounded_t(px(shape.top_radius_px))
        .rounded_b(px(shape.bottom_radius_px))
        .font_family(mono.clone())
        .text_size(px(UI_TEXT_PX))
        .line_height(px(shape.line_px));
    if let Some(bg) = row_bg {
        row = row.bg(bg);
    }
    row.child(gutter)
        .child(
            div()
                .w(px(18.0))
                .flex_shrink_0()
                .text_center()
                .text_color(sign_color)
                .child(sign),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pr(px(12.0))
                .when(!word_wrap, |el| el.overflow_hidden().whitespace_nowrap())
                .text_color(pal.code_fg)
                .child(code),
        )
        .into_any_element()
}

/// One half of a split diff row with its code already built. `None` draws the empty side
/// opposite an added or removed line.
fn split_side_with(
    line: Option<(&DiffLine, AnyElement)>,
    pal: &DiffPalette,
    mono: &SharedString,
    word_wrap: bool,
    comment: Option<GutterComment>,
) -> AnyElement {
    let Some((line, code)) = line else {
        return h_flex()
            .flex_1()
            .min_w_0()
            .font_family(mono.clone())
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .child(
                div()
                    .w(px(38.0))
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(pal.divider)
                    .child(" "),
            )
            .child(div().flex_1().min_w_0().child(" "))
            .into_any_element();
    };
    let (row_bg, gutter_bg, sign, sign_color, line_no) = match line.kind {
        DiffLineKind::Added => (
            Some(pal.added_bg),
            Some(pal.added_gutter_bg),
            "+",
            pal.added,
            line.new_line.map_or_else(String::new, |n| n.to_string()),
        ),
        DiffLineKind::Removed => (
            Some(pal.removed_bg),
            Some(pal.removed_gutter_bg),
            "-",
            pal.removed,
            line.old_line.map_or_else(String::new, |n| n.to_string()),
        ),
        DiffLineKind::Context => (
            None,
            None,
            " ",
            pal.muted,
            line.old_line
                .or(line.new_line)
                .map_or_else(String::new, |n| n.to_string()),
        ),
    };
    let mut side = h_flex()
        .flex_1()
        .min_w_0()
        .font_family(mono.clone())
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX));
    if let Some(bg) = row_bg {
        side = side.bg(bg);
    }
    let gutter = div()
        .w(px(38.0))
        .flex_shrink_0()
        .pr(px(6.0))
        .border_r_1()
        .border_color(pal.divider)
        .when_some(gutter_bg, |el, bg| el.bg(bg))
        .text_right()
        .text_color(pal.gutter_fg)
        .child(line_no);
    side.child(GutterComment::attach(gutter, comment, pal))
        .child(
            div()
                .w(px(16.0))
                .flex_shrink_0()
                .text_center()
                .text_color(sign_color)
                .child(sign),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pr(px(8.0))
                .when(!word_wrap, |el| el.overflow_hidden().whitespace_nowrap())
                .text_color(pal.code_fg)
                .child(code),
        )
        .into_any_element()
}

/// Renders one diff line with syntect [`HighlightSpan`] runs via `StyledText`.
pub fn styled_diff_line(fallback: &str, spans: Option<&[HighlightSpan]>) -> gpui_kit::StyledText {
    let (text, runs) = diff_line_runs(fallback, spans);
    if runs.is_empty() {
        gpui_kit::StyledText::new(text)
    } else {
        gpui_kit::StyledText::new(text).with_highlights(runs)
    }
}

/// [`styled_diff_line`] with `link` (a byte range of the drawn text) underlined in `color`, as
/// a resolved Cmd-hover definition shows.
pub(crate) fn linked_diff_line(
    fallback: &str,
    spans: Option<&[HighlightSpan]>,
    link: std::ops::Range<usize>,
    color: Hsla,
) -> gpui_kit::StyledText {
    let (text, runs) = diff_line_runs(fallback, spans);
    let link = link.start.min(text.len())..link.end.min(text.len());
    let underline = gpui_kit::UnderlineStyle {
        thickness: px(1.0),
        color: Some(color),
        wavy: false,
    };
    let mut linked = Vec::with_capacity(runs.len() + 2);
    if runs.is_empty() && !link.is_empty() {
        linked.push((
            link.clone(),
            gpui_kit::HighlightStyle {
                underline: Some(underline),
                ..Default::default()
            },
        ));
    }
    for (range, style) in runs {
        let inside = range.start.max(link.start)..range.end.min(link.end);
        if inside.is_empty() {
            linked.push((range, style));
            continue;
        }
        if range.start < inside.start {
            linked.push((range.start..inside.start, style));
        }
        let mut underlined = style;
        underlined.underline = Some(underline);
        linked.push((inside.clone(), underlined));
        if inside.end < range.end {
            linked.push((inside.end..range.end, style));
        }
    }
    gpui_kit::StyledText::new(text).with_highlights(linked)
}

/// The drawn text of one diff line and its syntax runs. An empty line draws one space.
fn diff_line_runs(
    fallback: &str,
    spans: Option<&[HighlightSpan]>,
) -> (
    String,
    Vec<(std::ops::Range<usize>, gpui_kit::HighlightStyle)>,
) {
    let Some(spans) = spans else {
        let text = if fallback.is_empty() { " " } else { fallback };
        return (text.to_owned(), Vec::new());
    };
    let mut text = String::new();
    let mut runs = Vec::with_capacity(spans.len());
    for span in spans {
        let start = text.len();
        text.push_str(&span.text);
        let end = text.len();
        if end > start {
            let mut style = gpui_kit::HighlightStyle {
                color: Some(to_hsla(span.color)),
                ..Default::default()
            };
            if span.bold {
                style.font_weight = Some(FontWeight::BOLD);
            }
            if span.italic {
                style.font_style = Some(gpui_kit::FontStyle::Italic);
            }
            runs.push((start..end, style));
        }
    }
    if text.is_empty() {
        return (" ".to_owned(), Vec::new());
    }
    (text, runs)
}

/// Queries `orchestration.getThreadProjection` to discover sorted ready checkpoint turn ordinals
/// for the scope dropdown and full-thread diff upper bound.
async fn resolve_checkpoint_turns(conn: &Connection, thread_id: &str) -> Result<Vec<i64>, String> {
    let projection: Value = conn
        .call_json(
            "orchestration.getThreadProjection",
            json!({ "threadId": thread_id }),
        )
        .await
        .map_err(|e| e.to_string())?;

    let checkpoints = projection
        .get("checkpoints")
        .or_else(|| projection.get("thread").and_then(|t| t.get("checkpoints")))
        .and_then(Value::as_array);

    let mut ordinals: Vec<i64> = checkpoints
        .into_iter()
        .flatten()
        .filter(|cp| cp.get("status").and_then(Value::as_str) == Some("ready"))
        .filter_map(|cp| {
            cp.get("appRunOrdinal")
                .or_else(|| cp.get("turnCount"))
                .and_then(Value::as_i64)
        })
        .filter(|&n| n > 0)
        .collect();
    ordinals.sort_unstable();
    ordinals.dedup();
    Ok(ordinals)
}

/// Pairs unified hunk lines into `(left_index, right_index)` rows for side-by-side split diff:
/// context lines appear on both sides, while contiguous `Removed` + `Added` blocks align pairwise.
fn pair_split_diff_rows(lines: &[DiffLine]) -> Vec<(Option<usize>, Option<usize>)> {
    let mut rows = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        match lines[i].kind {
            DiffLineKind::Context => {
                rows.push((Some(i), Some(i)));
                i += 1;
            }
            DiffLineKind::Removed => {
                let rem_start = i;
                while i < lines.len() && lines[i].kind == DiffLineKind::Removed {
                    i += 1;
                }
                let rem_end = i;
                let add_start = i;
                while i < lines.len() && lines[i].kind == DiffLineKind::Added {
                    i += 1;
                }
                let add_end = i;
                let rem_len = rem_end - rem_start;
                let add_len = add_end - add_start;
                let count = rem_len.max(add_len);
                for offset in 0..count {
                    let left = (offset < rem_len).then_some(rem_start + offset);
                    let right = (offset < add_len).then_some(add_start + offset);
                    rows.push((left, right));
                }
            }
            DiffLineKind::Added => {
                rows.push((None, Some(i)));
                i += 1;
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;

    use super::*;

    const THREE_FILE_PATCH: &str = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1,2 +1,2 @@
 keep
-old
+new
diff --git a/img.png b/img.png
Binary files a/img.png and b/img.png differ
diff --git a/c.rs b/c.rs
--- a/c.rs
+++ b/c.rs
@@ -1,1 +1,2 @@
 keep
+added
@@ -9,1 +10,1 @@
-x
+y
";

    #[test]
    fn build_rows_flattens_files_with_headers_ends_and_tail() {
        let files = parse_unified_diff(THREE_FILE_PATCH);
        assert_eq!(files.len(), 3);
        let (rows, starts) = build_rows(&files, DiffViewMode::Unified);
        // a.rs: header, hunk, 3 lines, end. img.png: header, notice, end.
        // c.rs: header, hunk, 2 lines, hunk, 2 lines, end. Then the tail.
        assert_eq!(starts, vec![0, 6, 9]);
        assert_eq!(rows.len(), 9 + 1 + 1 + 2 + 1 + 2 + 1 + 1);
        assert_eq!(rows[0], DiffRow::Header { file: 0 });
        assert_eq!(
            rows[7],
            DiffRow::Notice {
                file: 1,
                kind: NoticeKind::Binary
            }
        );
        assert_eq!(rows[5], DiffRow::FileEnd { file: 0 });
        assert_eq!(rows.last(), Some(&DiffRow::Tail));
    }

    #[test]
    fn build_rows_pairs_changes_in_split_mode() {
        let files = parse_unified_diff(THREE_FILE_PATCH);
        let (rows, _) = build_rows(&files, DiffViewMode::Split);
        // a.rs: context row, then the removed and added lines side by side.
        assert_eq!(
            rows[2],
            DiffRow::Split {
                file: 0,
                hunk: 0,
                left: Some(0),
                right: Some(0)
            }
        );
        assert_eq!(
            rows[3],
            DiffRow::Split {
                file: 0,
                hunk: 0,
                left: Some(1),
                right: Some(2)
            }
        );
        assert_eq!(rows[4], DiffRow::FileEnd { file: 0 });

        // The same over many files: every section starts at its own header, and none is lost.
        let files = parse_unified_diff(&large_patch(100, None));
        assert_eq!(files.len(), LARGE_FILES);
        for (mode, per_group) in [(DiffViewMode::Unified, 17), (DiffViewMode::Split, 15)] {
            let (rows, starts) = build_rows(&files, mode);
            assert_eq!(rows.len(), 100 * per_group + 1, "{mode:?}");
            assert_eq!(starts.len(), files.len());
            for (file, &start) in starts.iter().enumerate() {
                assert_eq!(rows[start], DiffRow::Header { file });
                assert_eq!(file_for_row(&starts, start), file);
            }
        }
    }

    const LARGE_FILES: usize = 300;

    /// [`THREE_FILE_PATCH`] `groups` times, each in a folder of its own. `edited` changes a line
    /// of that group's first file.
    fn large_patch(groups: usize, edited: Option<usize>) -> String {
        (0..groups)
            .map(|group| {
                let patch = THREE_FILE_PATCH
                    .replace(" a/", &format!(" a/{group}/"))
                    .replace(" b/", &format!(" b/{group}/"));
                if edited == Some(group) {
                    patch.replace("+new", "+newer")
                } else {
                    patch
                }
            })
            .collect()
    }

    /// Scrolling, a jump near the end, another view and a refresh build only what is near the
    /// viewport, in the diff and in the list of files.
    #[gpui_kit::test]
    fn a_large_diff_builds_only_the_rows_near_the_viewport(cx: &mut gpui_kit::TestAppContext) {
        // The rows of 500px and the overdraw on either side, whatever they hold.
        const MOST_FILES: usize = 60;
        let (window, panel) = open_panel_at(cx, 900.0, 537.0, "dark-ocean", |panel| {
            load(panel, &large_patch(100, None), "turn");
        });
        let list_rows = |cx: &mut gpui_kit::TestAppContext| {
            cx.update_window(window, |_, window, _| {
                (0..LARGE_FILES)
                    .filter(|index| {
                        let id = SharedString::from(format!("diff-file-{index}"));
                        window.try_find(id).is_some()
                    })
                    .collect::<Vec<_>>()
            })
            .expect("a window")
        };
        let built = |cx: &mut gpui_kit::TestAppContext| {
            panel.read_with(cx, |panel, _| {
                let mut files: Vec<_> = panel.highlights.keys().copied().collect();
                files.sort_unstable();
                files
            })
        };
        let rows = list_rows(cx);
        assert!(rows.len() <= 20 && rows[0] == 0, "{rows:?}");
        assert!(built(cx).len() < MOST_FILES, "{:?}", built(cx));

        // A wheel step builds a few more, not the rest.
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "diff-file-header-0",
                gpui_kit::ScrollDelta::Pixels(point(px(0.0), px(-300.0))),
                cx,
            );
        })
        .expect("a window");
        frames(cx, window);
        assert!(panel.read_with(cx, |panel, _| panel.selected_index) > 0);
        assert!(built(cx).len() < MOST_FILES);

        // A jump near the end builds nothing of what it passes.
        panel.update(cx, |panel, cx| {
            panel.highlights.clear();
            panel.select_file(270, cx);
        });
        frames(cx, window);
        assert!(shown(cx, window, "diff-file-header-270"));
        let files = built(cx);
        assert!(files.len() < MOST_FILES && files[0] > 200, "{files:?}");
        assert!(list_rows(cx).len() <= 20);
        click(cx, window, "diff-viewed-270");

        // The other view, and a refresh of the same scope, stay on the file.
        panel.update(cx, |panel, cx| {
            panel.highlights.clear();
            panel.toggle_view_mode(cx);
        });
        frames(cx, window);
        assert_eq!(panel.read_with(cx, |panel, _| panel.selected_index), 270);
        assert!(
            shown(cx, window, "diff-file-header-270"),
            "before a refresh"
        );
        panel.update(cx, |panel, cx| {
            let files = parse_unified_diff(&large_patch(100, Some(80)));
            let selected = loaded_files(panel).expect("loaded")[panel.selected_index]
                .display_path
                .clone();
            panel.install_files(files, "turn".to_owned(), Some(selected));
            cx.notify();
        });
        frames(cx, window);
        assert_eq!(panel.read_with(cx, |panel, _| panel.selected_index), 270);
        assert!(shown(cx, window, "diff-file-header-270"));
        let files = built(cx);
        assert!(files.len() < MOST_FILES && files[0] > 200, "{files:?}");
        let marked: Vec<_> = viewed_files(cx, &panel)
            .into_iter()
            .enumerate()
            .filter_map(|(index, viewed)| viewed.then_some(index))
            .collect();
        assert_eq!(marked, [270], "an unchanged file keeps its mark");
    }

    #[test]
    fn build_rows_of_no_files_is_empty() {
        let (rows, starts) = build_rows(&[], DiffViewMode::Unified);
        assert!(rows.is_empty());
        assert!(starts.is_empty());
    }

    #[test]
    fn file_for_row_finds_the_section_holding_a_row() {
        let starts = [0, 6, 9];
        assert_eq!(file_for_row(&starts, 0), 0);
        assert_eq!(file_for_row(&starts, 5), 0);
        assert_eq!(file_for_row(&starts, 6), 1);
        assert_eq!(file_for_row(&starts, 8), 1);
        assert_eq!(file_for_row(&starts, 9), 2);
        // Rows past the last header, such as the tail, belong to the last file.
        assert_eq!(file_for_row(&starts, 99), 2);
        assert_eq!(file_for_row(&[], 4), 0);
    }

    #[test]
    fn sticky_header_is_pushed_only_while_the_next_header_is_within_one_header() {
        assert!((sticky_push(200.0) - 0.0).abs() < f32::EPSILON);
        assert!((sticky_push(FILE_HEADER_HEIGHT_PX) - 0.0).abs() < f32::EPSILON);
        assert!((sticky_push(20.0) - -14.0).abs() < f32::EPSILON);
        assert!((sticky_push(0.0) - -FILE_HEADER_HEIGHT_PX).abs() < f32::EPSILON);
    }

    /// Scrolls the diff so that `offset` of row `row` is above its top, and draws it.
    fn scroll_to_row(
        cx: &mut gpui_kit::TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        panel: &Entity<DiffPanel>,
        row: usize,
        offset: f32,
    ) {
        panel.update(cx, |panel, cx| {
            panel.list_state.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(offset),
            });
            panel.sync_selection_with_scroll();
            cx.notify();
        });
        frames(cx, window);
    }

    /// The pinned header follows the reader from file to file: it is level with the list's first
    /// row, leaves as the next one arrives, and its checkbox marks only the file it names.
    #[gpui_kit::test]
    fn sticky_header_hands_over_to_the_next_file(cx: &mut gpui_kit::TestAppContext) {
        let (window, panel) = open_panel_at(cx, 700.0, 160.0, "dark-ocean", |panel| {
            load(panel, THREE_FILE_PATCH, "turn");
        });
        let bar = bounds(cx, window, "diff-toolbar").bottom();
        let view = bounds(cx, window, "diff-actions").right();
        assert!(!shown(cx, window, "diff-sticky-header-0"), "at the top");

        // Just pinned, over the first pixels of its own header in the list.
        scroll_to_row(cx, window, &panel, 0, 5.0);
        let pinned = bounds(cx, window, "diff-sticky-header-0");
        assert_eq!((pinned.top(), pinned.size.height), (bar, px(34.0)));
        let path = bounds(cx, window, "diff-sticky-header-path-0");
        let row = bounds(cx, window, "diff-file-path-0");
        assert_eq!(path.center().y, row.center().y);
        assert_eq!(path.center().y - bar, px(18.0));
        // One press marks it once, though the header in the list is right below.
        click(cx, window, "diff-sticky-viewed-0");
        assert_eq!(viewed_files(cx, &panel), [true, false, false]);
        click(cx, window, "diff-sticky-viewed-0");
        assert_eq!(viewed_files(cx, &panel), [false, false, false]);

        // Ten pixels of the first file are left: the next header pushes the pinned one out.
        let end = panel.read_with(cx, |panel, _| panel.file_starts[1] - 1);
        scroll_to_row(
            cx,
            window,
            &panel,
            end,
            FILE_END_GAP_PX + HEADER_LINE_PX - 10.0,
        );
        let leaving = bounds(cx, window, "diff-sticky-header-0");
        let next = bounds(cx, window, "diff-file-header-1");
        assert_eq!(leaving.top(), bar + px(10.0 - 34.0));
        assert_eq!(leaving.bottom(), next.top(), "one line between the two");
        assert!(!shown(cx, window, "diff-sticky-header-1"));
        click(cx, window, "diff-viewed-1");
        assert_eq!(viewed_files(cx, &panel), [false, true, false]);

        // The next file is pinned in its turn, and only that one.
        let second = panel.read_with(cx, |panel, _| panel.file_starts[1]);
        scroll_to_row(cx, window, &panel, second, 0.0);
        assert!(!shown(cx, window, "diff-sticky-header-0"));
        assert!(!shown(cx, window, "diff-sticky-header-1"));
        assert_eq!(bounds(cx, window, "diff-file-header-1").top(), bar);
        scroll_to_row(cx, window, &panel, second, 20.0);
        assert!(shown(cx, window, "diff-sticky-header-1"));
        assert_eq!(panel.read_with(cx, |panel, _| panel.selected_index), 1);
        // Its checkbox reacts to its right edge too, where the scrollbar shows below it.
        let hit = bounds(cx, window, "diff-sticky-viewed-1");
        assert_eq!(hit.right(), view);
        cx.update_window(window, |_, window, cx| {
            window.click_at("diff-sticky-viewed-1", point(px(26.0), px(14.0)), cx);
        })
        .expect("a window");
        assert_eq!(viewed_files(cx, &panel), [false, false, false]);
        assert!(
            shown(cx, window, "diff-sticky-header-1"),
            "nothing scrolled"
        );
    }

    #[gpui_kit::test]
    fn the_list_the_header_and_the_checkbox_line_up(cx: &mut gpui_kit::TestAppContext) {
        for (theme, width) in [("dark-ocean", 900.0), ("conn-light", 360.0)] {
            let (window, panel) = open_panel_at(cx, width, 500.0, theme, |panel| {
                load(panel, THREE_FILE_PATCH, "turn");
            });
            let bar = bounds(cx, window, "diff-toolbar");
            assert_eq!(bar.size, size(px(width), px(37.0)));
            // A row's bounds hold its 28px and half of the 2px gap on either side of it.
            let first = bounds(cx, window, "diff-file-0");
            let second = bounds(cx, window, "diff-file-1");
            let list = bounds(cx, window, "diff-files");
            assert_eq!(first.top() + px(1.0) - bar.bottom(), px(4.0));
            assert_eq!(first.size.height, px(30.0));
            assert_eq!(second.top(), first.bottom());
            assert_eq!(first.left() - list.left(), px(4.0));
            assert_eq!(list.right() - first.right(), px(4.0));

            let header = bounds(cx, window, "diff-file-header-0");
            assert_eq!((header.top(), header.size.height), (bar.bottom(), px(34.0)));
            assert_eq!(header.left() - list.right(), px(1.0), "the line between");
            for id in ["diff-file-path-0", "diff-file-header-path-0"] {
                let text = bounds(cx, window, id);
                assert_eq!(text.center().y - bar.bottom(), px(18.0), "{id}");
            }
            let tree = bounds(cx, window, "diff-tree-toggle-btn");
            let hit = bounds(cx, window, "diff-viewed-0");
            let checkbox = bounds(cx, window, "diff-viewed-box-0");
            assert_eq!(checkbox.size, size(px(14.0), px(14.0)));
            assert_eq!(hit.size, size(px(28.0), px(28.0)));
            assert_eq!(checkbox.center(), hit.center());
            assert_eq!(hit.center().x, tree.center().x, "at {width}");
            assert_eq!(hit.center().y - bar.bottom(), px(18.0));

            // The edge of what reacts marks its own file, and only that.
            cx.update_window(window, |_, window, cx| {
                window.click_at("diff-viewed-0", point(px(1.0), px(1.0)), cx);
            })
            .expect("a window");
            assert_eq!(viewed_files(cx, &panel), [true, false, false]);
            // The gap between two rows belongs to the nearer one.
            cx.update_window(window, |_, window, cx| {
                window.click_at("diff-file-1", point(px(20.0), px(0.5)), cx);
            })
            .expect("a window");
            assert_eq!(panel.read_with(cx, |panel, _| panel.selected_index), 1);
        }
    }

    /// A list at its widest leaves the header's checkbox whole while the panel narrows across the
    /// 440px breakpoint, and is as wide as before once there is room again.
    #[gpui_kit::test]
    fn a_wide_list_never_hides_the_checkbox(cx: &mut gpui_kit::TestAppContext) {
        let (window, panel) = open_panel_at(cx, 900.0, 160.0, "dark-ocean", |panel| {
            let mut files = parse_unified_diff(THREE_FILE_PATCH);
            // The longest counts a header may show.
            files[0].additions = 123_456;
            files[0].deletions = 123_456;
            panel.install_files(files, "turn".to_owned(), None);
            panel.file_list_width = FILE_LIST_MAX_WIDTH_PX;
        });
        for (width, list) in [
            (900.0, 420.0),
            (660.0, 420.0),
            (600.0, 399.0),
            (441.0, 240.0),
            (440.0, 239.0),
            (439.0, 439.0 * 0.45),
            (360.0, 162.0),
            (440.0, 239.0),
            (900.0, 420.0),
        ] {
            cx.simulate_window_resize(window, size(px(width), px(160.0)));
            frames(cx, window);
            let shown_list = f32::from(bounds(cx, window, "diff-files").size.width);
            assert!((shown_list - list).abs() < 0.6, "{shown_list} at {width}");
            assert_eq!(
                panel.read_with(cx, |panel, _| panel.file_list_width),
                FILE_LIST_MAX_WIDTH_PX
            );
            let tree = bounds(cx, window, "diff-tree-toggle-btn");
            for (offset, id) in [(0.0, "diff-viewed-0"), (5.0, "diff-sticky-viewed-0")] {
                scroll_to_row(cx, window, &panel, 0, offset);
                let hit = bounds(cx, window, id);
                assert_eq!(hit.size, size(px(28.0), px(28.0)), "{id} at {width}");
                assert_eq!(hit.center().x, tree.center().x, "{id} at {width}");
                assert!(
                    hit.left() > bounds(cx, window, "diff-split-handle").right(),
                    "{id} at {width}"
                );
                // It reacts from its first pixel to its last.
                for x in [0.5, 27.5] {
                    let before = viewed_files(cx, &panel)[0];
                    cx.update_window(window, |_, window, cx| {
                        window.click_at(id, point(px(x), px(14.0)), cx);
                    })
                    .expect("a window");
                    assert_ne!(viewed_files(cx, &panel)[0], before, "{id} {x} at {width}");
                }
            }
        }
        // A drag starts from what shows, and a double click brings the first width back.
        cx.simulate_window_resize(window, size(px(440.0), px(160.0)));
        frames(cx, window);
        let from = bounds(cx, window, "diff-split-handle").center();
        cx.update_window(window, |_, window, cx| {
            window.drag(from, from - point(px(20.0), px(0.0)), cx);
        })
        .expect("a window");
        frames(cx, window);
        assert_eq!(bounds(cx, window, "diff-files").size.width, px(219.0));
        cx.update_window(window, |_, window, cx| {
            window.double_click("diff-split-handle", cx);
        })
        .expect("a window");
        frames(cx, window);
        assert_eq!(bounds(cx, window, "diff-files").size.width, px(216.0));
    }

    /// What a read of the branch's changes brings: `patch` against `base_ref`, which the server
    /// resolved to `resolved`.
    fn read_branch(panel: &mut DiffPanel, base_ref: Option<&str>, resolved: &str, patch: &str) {
        panel.base_ref = base_ref.map(str::to_owned);
        let loaded = LoadedScope {
            requested: DiffScope::Branch,
            scope: DiffScope::Branch,
            base_ref: panel.base_ref.clone(),
            resolved_base_ref: Some(resolved.to_owned()),
            resolved_head_ref: Some("feature".to_owned()),
            turns: Vec::new(),
            commits: Vec::new(),
            selected: panel.selected_file(),
            files: Ok(parse_unified_diff(patch)),
        };
        panel.finish_load(loaded);
    }

    /// The same patch against another base is another comparison, whatever the base is called.
    #[gpui_kit::test]
    fn viewed_marks_stay_with_the_base_they_were_made_on(cx: &mut gpui_kit::TestAppContext) {
        let panel = test_panel(cx);
        let read = |cx: &mut gpui_kit::TestAppContext, base, resolved, patch: &str| {
            panel.update(cx, |panel, _| read_branch(panel, base, resolved, patch));
            viewed_files(cx, &panel)
        };
        let toggle = |cx: &mut gpui_kit::TestAppContext, file| {
            panel.update(cx, |panel, _| panel.toggle_viewed(file));
        };
        let patch = THREE_FILE_PATCH;
        assert_eq!(read(cx, None, "main", patch), [false; 3]);
        toggle(cx, 0);
        // A branch that is named as the automatic base once was, with a mark of its own.
        assert_eq!(read(cx, Some("auto"), "auto", patch), [false; 3]);
        toggle(cx, 1);
        assert_eq!(read(cx, None, "main", patch), [true, false, false]);
        assert_eq!(read(cx, Some("auto"), "auto", patch), [false, true, false]);
        // The branch the automatic base is now, chosen by name.
        assert_eq!(read(cx, Some("main"), "main", patch), [false; 3]);
        // The automatic base becomes another branch, and then the first again. The reader chose
        // nothing else, so the file stays chosen.
        panel.update(cx, |panel, _| read_branch(panel, None, "main", patch));
        panel.update(cx, |panel, _| panel.selected_index = 2);
        assert_eq!(read(cx, None, "next", patch), [false; 3]);
        assert_eq!(panel.read_with(cx, |panel, _| panel.selected_index), 2);
        toggle(cx, 2);
        assert_eq!(read(cx, None, "main", patch), [true, false, false]);
        // A refresh keeps the mark until the file's content changes.
        assert_eq!(read(cx, None, "main", patch), [true, false, false]);
        let edited = patch.replace("+new", "+newer");
        assert_eq!(read(cx, None, "main", &edited), [false; 3]);
    }

    /// A short last file, chosen under a long one that fills the top of the viewport, stays in
    /// sight through another view and a refresh.
    #[gpui_kit::test]
    fn a_view_switch_keeps_the_chosen_file_in_sight(cx: &mut gpui_kit::TestAppContext) {
        use std::fmt::Write as _;
        let mut patch = String::from(
            "diff --git a/long.rs b/long.rs\n--- a/long.rs\n+++ b/long.rs\n@@ -1,200 +1,200 @@\n",
        );
        for line in 0..200 {
            let _ = writeln!(patch, "-old {line}\n+new {line}");
        }
        patch.push_str(
            "diff --git a/short.rs b/short.rs\n--- a/short.rs\n+++ b/short.rs\n@@ -1,1 +1,1 @@\n-a\n+b\n",
        );
        let text = patch.clone();
        let (window, panel) = open_panel_at(cx, 700.0, 500.0, "dark-ocean", move |panel| {
            read_branch(panel, None, "main", &text);
        });
        // Read again now that the list has its layout: from then on it knows about how high the rows
        // out of sight are, and the wheel reaches the end.
        panel.update(cx, |panel, cx| {
            read_branch(panel, None, "main", &patch);
            cx.notify();
        });
        frames(cx, window);
        // To the end by wheel: the long file is still at the top.
        for _ in 0..3 {
            cx.update_window(window, |_, window, cx| {
                window.scroll(
                    "diff-body-scroll",
                    gpui_kit::ScrollDelta::Pixels(point(px(0.0), px(-100_000.0))),
                    cx,
                );
            })
            .expect("a window");
            frames(cx, window);
        }
        assert_eq!(panel.read_with(cx, |panel, _| panel.top_file()), Some(0));
        click(cx, window, "diff-file-header-path-1");

        let assert_in_sight = |cx: &mut gpui_kit::TestAppContext, case: &str| {
            assert_eq!(
                panel.read_with(cx, |panel, _| panel.selected_index),
                1,
                "{case}"
            );
            let header = bounds(cx, window, "diff-file-header-1");
            let bar = bounds(cx, window, "diff-toolbar").bottom();
            assert!(
                header.top() >= bar && header.bottom() <= px(490.0),
                "{case}: {header:?}"
            );
            // The long file above it has its header pinned, though the jump stopped short.
            assert!(shown(cx, window, "diff-sticky-header-0"), "{case}");
        };
        assert_in_sight(cx, "chosen");
        for case in ["split", "unified"] {
            click(cx, window, "diff-mode-toggle-btn");
            assert_in_sight(cx, case);
            panel.update(cx, |panel, cx| {
                read_branch(panel, None, "main", &patch);
                cx.notify();
            });
            frames(cx, window);
            assert_in_sight(cx, "refreshed");
        }

        // The jump draws the pinned header itself, without waiting for the next event.
        panel.update(cx, |panel, cx| panel.select_file(0, cx));
        cx.run_until_parked();
        assert!(!shown(cx, window, "diff-sticky-header-0"));
        panel.update(cx, |panel, cx| panel.select_file(1, cx));
        cx.run_until_parked();
        assert_in_sight(cx, "jumped to");

        // A chosen file that is out of sight, as after a drag of the scrollbar, takes no one back.
        panel.update(cx, |panel, cx| {
            panel
                .list_state
                .set_offset_from_scrollbar(point(px(0.0), px(-400.0)));
            cx.notify();
        });
        frames(cx, window);
        click(cx, window, "diff-mode-toggle-btn");
        assert_eq!(panel.read_with(cx, |panel, _| panel.top_file()), Some(0));
        assert_eq!(panel.read_with(cx, |panel, _| panel.selected_index), 0);
        assert!(!shown(cx, window, "diff-file-header-1"));
    }

    /// The bar shows what was counted when the files loaded. A scroll step or a jump counts
    /// nothing: with other totals in their place, those stay on show.
    #[gpui_kit::test]
    fn the_bar_counts_the_files_only_when_they_load(cx: &mut gpui_kit::TestAppContext) {
        for width in [360.0, 900.0] {
            let (window, panel) = open_panel_at(cx, width, 500.0, "dark-ocean", |panel| {
                load(panel, &large_patch(400, None), "turn");
            });
            let totals =
                |cx: &mut gpui_kit::TestAppContext| panel.read_with(cx, |panel, _| panel.totals);
            let counted = DiffTotals {
                files: 1200,
                additions: 1200,
                deletions: 800,
            };
            assert_eq!(totals(cx), counted);
            let width_shown = |cx: &mut gpui_kit::TestAppContext| {
                shown(cx, window, "diff-totals")
                    .then(|| bounds(cx, window, "diff-totals").size.width)
            };
            let honest = width_shown(cx);
            assert_eq!(honest.is_some(), width > 440.0);
            let other = DiffTotals {
                files: 1200,
                additions: 123_456_789,
                deletions: 123_456_789,
            };
            panel.update(cx, |panel, cx| {
                panel.totals = other;
                cx.notify();
            });
            frames(cx, window);
            let marked = width_shown(cx);
            assert!(honest.is_none() || marked > honest);
            cx.update_window(window, |_, window, cx| {
                window.scroll(
                    "diff-file-header-0",
                    gpui_kit::ScrollDelta::Pixels(point(px(0.0), px(-300.0))),
                    cx,
                );
            })
            .expect("a window");
            frames(cx, window);
            panel.update(cx, |panel, cx| panel.select_file(1100, cx));
            frames(cx, window);
            assert_eq!((totals(cx), width_shown(cx)), (other, marked));

            // A refresh and another scope count anew.
            panel.update(cx, |panel, cx| {
                load(panel, &large_patch(400, None), "turn");
                cx.notify();
            });
            frames(cx, window);
            assert_eq!((totals(cx), width_shown(cx)), (counted, honest));
            panel.update(cx, |panel, _| load(panel, THREE_FILE_PATCH, "other"));
            assert_eq!(
                totals(cx),
                DiffTotals {
                    files: 3,
                    additions: 3,
                    deletions: 2
                }
            );
        }
    }

    #[gpui_kit::test]
    fn the_list_resizes_resets_and_keeps_its_width_in_a_narrow_panel(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let drag =
            |cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, by: f32| {
                let from = bounds(cx, window, "diff-split-handle").center();
                cx.update_window(window, |_, window, cx| {
                    window.drag(from, from + point(px(by), px(0.0)), cx);
                })
                .expect("a window");
                frames(cx, window);
                f32::from(bounds(cx, window, "diff-files").size.width)
            };
        let kept = |cx: &mut gpui_kit::TestAppContext, panel: &Entity<DiffPanel>| {
            panel.read_with(cx, |panel, _| panel.file_list_width)
        };
        let reset = |cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle| {
            cx.update_window(window, |_, window, cx| {
                window.double_click("diff-split-handle", cx);
            })
            .expect("a window");
            frames(cx, window);
        };

        let (window, panel) = open_panel_at(cx, 900.0, 500.0, "dark-ocean", |panel| {
            load(panel, THREE_FILE_PATCH, "turn");
        });
        assert_eq!(drag(cx, window, 60.0), 276.0);
        assert_eq!(drag(cx, window, 900.0), FILE_LIST_MAX_WIDTH_PX);
        assert_eq!(drag(cx, window, -900.0), FILE_LIST_MIN_WIDTH_PX);
        reset(cx, window);
        assert_eq!(kept(cx, &panel), FILE_LIST_WIDTH_PX);

        // 45% of 400px, while the wider choice stays for a wider panel.
        let (window, panel) = open_panel_at(cx, 400.0, 500.0, "dark-ocean", |panel| {
            load(panel, THREE_FILE_PATCH, "turn");
            panel.file_list_width = 300.0;
        });
        assert_eq!(bounds(cx, window, "diff-files").size.width, px(180.0));
        assert_eq!(drag(cx, window, 40.0), 180.0);
        assert_eq!(kept(cx, &panel), 300.0);
        // The line follows the pointer at once from where it stands.
        assert_eq!(drag(cx, window, -20.0), 160.0);
        assert_eq!(kept(cx, &panel), 160.0);
        reset(cx, window);
        assert_eq!(bounds(cx, window, "diff-files").size.width, px(180.0));
        assert_eq!(kept(cx, &panel), FILE_LIST_WIDTH_PX);
    }

    #[test]
    fn turn_scope_diffs_a_turn_against_the_one_before_it() {
        assert_eq!(turn_scope(1, &[]), DiffScope::Turn { from: 0, to: 1 });
        assert_eq!(turn_scope(4, &[]), DiffScope::Turn { from: 3, to: 4 });
        // Known checkpoints decide the base, as the scope menu lists them.
        assert_eq!(
            turn_scope(5, &[1, 3, 5]),
            DiffScope::Turn { from: 3, to: 5 }
        );
        assert_eq!(turn_scope(1, &[1, 2]), DiffScope::Turn { from: 0, to: 1 });
    }

    #[test]
    fn find_file_for_path_matches_workspace_relative_and_suffix_paths() {
        let files = parse_unified_diff(THREE_FILE_PATCH);
        assert_eq!(find_file_for_path(&files, "a.rs"), Some(0));
        assert_eq!(find_file_for_path(&files, "./c.rs"), Some(2));
        assert_eq!(find_file_for_path(&files, "/work/tree/c.rs"), Some(2));
        assert_eq!(find_file_for_path(&files, "missing.rs"), None);
        assert_eq!(find_file_for_path(&files, ""), None);
    }

    fn test_panel(cx: &mut gpui_kit::TestAppContext) -> gpui_kit::Entity<DiffPanel> {
        let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
        let tokens = Tokens::derive(&theme);
        cx.new(|_| DiffPanel::new(tokens, None))
    }

    /// Opens a panel in a window of its own and fills it.
    fn open_panel_at(
        cx: &mut gpui_kit::TestAppContext,
        width: f32,
        height: f32,
        theme: &str,
        fill: impl FnOnce(&mut DiffPanel) + 'static,
    ) -> (gpui_kit::AnyWindowHandle, Entity<DiffPanel>) {
        let tokens = Tokens::derive(&conn_theme::theme_by_id(theme).expect("a built-in theme"));
        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::open_window(
                gpui_kit::WindowOptions {
                    window_bounds: Some(gpui_kit::WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(width), px(height)),
                    ))),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|_| {
                        let mut panel = DiffPanel::new(tokens, None);
                        fill(&mut panel);
                        panel
                    })
                },
            )
            .expect("test window opens")
        });
        frames(cx, window);
        (window, panel)
    }

    fn load(panel: &mut DiffPanel, patch: &str, scope_key: &str) {
        panel.install_files(parse_unified_diff(patch), scope_key.to_owned(), None);
    }

    fn frames(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle) {
        for _ in 0..2 {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("a window");
            cx.run_until_parked();
        }
    }

    fn bounds(
        cx: &mut gpui_kit::TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        id: &'static str,
    ) -> Bounds<Pixels> {
        cx.update_window(window, |_, window, _| window.find(id).bounds())
            .expect("a window")
    }

    fn shown(
        cx: &mut gpui_kit::TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        id: &'static str,
    ) -> bool {
        cx.update_window(window, |_, window, _| window.try_find(id).is_some())
            .expect("a window")
    }

    fn click(
        cx: &mut gpui_kit::TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        id: &'static str,
    ) {
        cx.update_window(window, |_, window, cx| window.click(id, cx))
            .expect("a window");
        frames(cx, window);
    }

    fn press(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, key: &str) {
        cx.update_window(window, |_, window, cx| window.press(key, cx))
            .expect("a window");
        frames(cx, window);
    }

    fn has_focus(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle) -> bool {
        cx.update_window(window, |_, window, cx| window.focused(cx).is_some())
            .expect("a window")
    }

    fn viewed_files(cx: &mut gpui_kit::TestAppContext, panel: &Entity<DiffPanel>) -> Vec<bool> {
        panel.read_with(cx, |panel, _| {
            loaded_files(panel)
                .expect("files are loaded")
                .iter()
                .enumerate()
                .map(|(index, file)| panel.is_viewed(index, file))
                .collect()
        })
    }

    const ACTIONS: [&str; 5] = [
        "diff-refresh-btn",
        "diff-whitespace-btn",
        "diff-mode-toggle-btn",
        "diff-wrap-btn",
        "diff-tree-toggle-btn",
    ];

    /// Every control of the bar is whole, inside its container and inside the panel.
    fn assert_bar_is_whole(
        cx: &mut gpui_kit::TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        width: f32,
        case: &str,
    ) {
        let source = bounds(cx, window, "diff-source");
        let actions = bounds(cx, window, "diff-actions");
        assert_eq!(bounds(cx, window, "diff-toolbar").size.height, px(37.0));
        assert_eq!(source.origin, point(px(4.0), px(4.0)), "{case} at {width}");
        assert_eq!(source.size.height, px(28.0));
        assert_eq!(actions.right(), px(width - 4.0), "{case} at {width}");
        assert_eq!(actions.size, size(px(132.0), px(28.0)), "{case} at {width}");
        assert!(
            source.right() + px(4.0) <= actions.left(),
            "{case} at {width}: {source:?} {actions:?}"
        );
        for (index, id) in ACTIONS.into_iter().enumerate() {
            let button = bounds(cx, window, id);
            assert_eq!(button.size, size(px(24.0), px(24.0)), "{id}");
            assert_eq!(
                button.left() - actions.left(),
                px(2.0 + 26.0 * index as f32),
                "{id}"
            );
        }
        let scope = bounds(cx, window, "diff-scope-trigger");
        let label = bounds(cx, window, "diff-scope-label");
        assert_eq!(scope.size.height, px(24.0));
        assert!(label.size.width > px(20.0), "{case} at {width}: {label:?}");
        assert!(scope.right() <= source.right());
    }

    #[gpui_kit::test]
    fn left_toolbar_controls_share_one_container_at_every_width(cx: &mut gpui_kit::TestAppContext) {
        for (width, file_count, totals) in [
            (900.0, true, true),
            (560.0, true, true),
            (559.0, false, true),
            (440.0, false, true),
            (439.0, false, false),
            (360.0, false, false),
        ] {
            let (window, panel) = open_panel_at(cx, width, 500.0, "dark-ocean", |panel| {
                panel.workspace_root = Some("/project".to_owned());
                panel.resolved_base_ref =
                    Some("origin/release-2026-12-a-very-long-base-branch-name".to_owned());
                panel.resolved_head_ref =
                    Some("feature/an-even-longer-head-branch-name-for-the-bar".to_owned());
                load(panel, THREE_FILE_PATCH, "branch:auto");
            });
            assert_bar_is_whole(cx, window, width, "long refs");
            let source = bounds(cx, window, "diff-source");
            let scope = bounds(cx, window, "diff-scope-trigger");
            let divider = bounds(cx, window, "diff-source-divider");
            let base = bounds(cx, window, "diff-base-ref-trigger");
            assert_eq!(divider.size, size(px(1.0), px(14.0)));
            assert_eq!(divider.left() - scope.right(), px(2.0));
            assert_eq!(base.left() - divider.right(), px(2.0));
            assert_eq!(base.size.height, px(24.0));
            assert!(base.size.width >= px(48.0), "{base:?} at {width}");
            assert_eq!(source.right() - base.right(), px(2.0));
            for id in ["diff-base-label", "diff-head-label"] {
                let label = bounds(cx, window, id);
                assert!(label.size.width >= px(28.0), "{id} {label:?} at {width}");
                assert!(label.left() >= base.left() && label.right() <= base.right());
            }
            assert_eq!(shown(cx, window, "diff-file-count"), file_count, "{width}");
            assert_eq!(shown(cx, window, "diff-totals"), totals, "{width}");
            if totals {
                let totals = bounds(cx, window, "diff-totals");
                assert!(totals.left() >= source.right());
                assert!(totals.right() <= bounds(cx, window, "diff-actions").left());
            }
            // What is shortened is named in full.
            let label = cx
                .update_window(window, |_, window, _| {
                    window
                        .find("diff-base-ref-trigger")
                        .label()
                        .map(str::to_owned)
                })
                .expect("a window");
            assert_eq!(
                label.as_deref(),
                Some(
                    "Compare base origin/release-2026-12-a-very-long-base-branch-name to \
                     feature/an-even-longer-head-branch-name-for-the-bar"
                )
            );
            // Both menus stay in the panel, 4px under their container.
            for (trigger, menu) in [
                ("diff-scope-trigger", "diff-scope-menu"),
                ("diff-base-ref-trigger", "diff-base-ref-menu"),
            ] {
                click(cx, window, trigger);
                let menu = bounds(cx, window, menu);
                assert_eq!(menu.top() - source.bottom(), px(4.0));
                assert!(menu.left() >= px(4.0) && menu.right() <= px(width - 8.0));
                click(cx, window, trigger);
            }
            assert!(panel.read_with(cx, |panel, _| panel.menu.is_none()));
        }
    }

    #[gpui_kit::test]
    fn the_bar_stays_whole_without_a_diff_and_with_turns_only(cx: &mut gpui_kit::TestAppContext) {
        type Fill = fn(&mut DiffPanel);
        let cases: [(&str, Fill); 6] = [
            ("loading", |panel| {
                panel.workspace_root = Some("/project".to_owned());
                panel.state = DiffLoadState::Loading;
            }),
            ("error", |panel| {
                panel.workspace_root = Some("/project".to_owned());
                panel.state = DiffLoadState::Error("Not connected to server.".to_owned());
            }),
            ("no changes", |panel| {
                panel.workspace_root = Some("/project".to_owned());
                load(panel, "", "branch:auto");
            }),
            ("no thread", |_| {}),
            ("turns only", |panel| {
                panel.scope = DiffScope::AllChanges;
                panel.available_turns = vec![1, 2];
                load(panel, THREE_FILE_PATCH, "all");
            }),
            ("a long commit", |panel| {
                panel.workspace_root = Some("/project".to_owned());
                panel.scope = DiffScope::Commit {
                    sha: "abcdef123456".to_owned(),
                    subject: "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW".to_owned(),
                };
                load(panel, THREE_FILE_PATCH, "commit");
            }),
        ];
        for (case, fill) in cases {
            for width in [900.0, 360.0] {
                let (window, panel) = open_panel_at(cx, width, 500.0, "conn-light", fill);
                assert_bar_is_whole(cx, window, width, case);
                let has_diff = panel.read_with(cx, |panel, _| !panel.rows.is_empty());
                assert_eq!(shown(cx, window, "diff-files"), has_diff, "{case}");
                assert_eq!(
                    shown(cx, window, "diff-totals"),
                    has_diff && width > 440.0,
                    "{case} at {width}"
                );
                // The list's button works in every state.
                click(cx, window, "diff-tree-toggle-btn");
                assert!(!panel.read_with(cx, |panel, _| panel.file_tree_open));
                assert!(!shown(cx, window, "diff-files"), "{case}");
                if case == "turns only" {
                    assert!(!shown(cx, window, "diff-base-ref-trigger"));
                    click(cx, window, "diff-scope-trigger");
                    assert!(shown(cx, window, "diff-scope-turn-2"));
                    assert!(!shown(cx, window, "diff-scope-branch"));
                    click(cx, window, "diff-scope-turn-2");
                    assert_eq!(
                        panel.read_with(cx, |panel, _| panel.scope.clone()),
                        DiffScope::Turn { from: 1, to: 2 }
                    );
                    assert!(!shown(cx, window, "diff-scope-menu"));
                }
            }
        }
    }

    #[gpui_kit::test]
    fn the_bar_works_by_keyboard_and_a_press_takes_no_focus(cx: &mut gpui_kit::TestAppContext) {
        let (window, panel) = open_panel_at(cx, 700.0, 500.0, "dark-ocean", |panel| {
            panel.workspace_root = Some("/project".to_owned());
            panel.available_turns = vec![1];
            panel.available_refs = vec!["main".to_owned(), "next".to_owned()];
            load(panel, THREE_FILE_PATCH, "branch:auto");
        });
        let scope =
            |cx: &mut gpui_kit::TestAppContext| panel.read_with(cx, |panel, _| panel.scope.clone());

        // Presses leave the focus where it was: here, nowhere.
        click(cx, window, "diff-wrap-btn");
        click(cx, window, "diff-scope-trigger");
        assert!(shown(cx, window, "diff-scope-menu"));
        assert!(!has_focus(cx, window));
        // A press on another control closes the menu.
        click(cx, window, "diff-wrap-btn");
        assert!(!shown(cx, window, "diff-scope-menu"));

        // Nothing has the focus yet for Tab to start from.
        cx.update_window(window, |_, window, cx| window.focus_next(cx))
            .expect("a window");
        frames(cx, window);
        press(cx, window, "enter");
        assert!(shown(cx, window, "diff-scope-menu"));
        press(cx, window, "escape");
        assert!(!shown(cx, window, "diff-scope-menu"));
        // The trigger still has the focus: from the chosen row to the last, back to the first and
        // one down.
        press(cx, window, "down");
        press(cx, window, "end");
        press(cx, window, "home");
        press(cx, window, "down");
        press(cx, window, "enter");
        assert_eq!(scope(cx), DiffScope::WorkingTree);
        assert!(!shown(cx, window, "diff-scope-menu"));
        press(cx, window, "space");
        press(cx, window, "end");
        press(cx, window, "space");
        assert_eq!(scope(cx), DiffScope::Turn { from: 0, to: 1 });

        panel.update(cx, |panel, cx| {
            panel.scope = DiffScope::Branch;
            load(panel, THREE_FILE_PATCH, "branch:auto");
            cx.notify();
        });
        frames(cx, window);
        press(cx, window, "tab");
        press(cx, window, "enter");
        assert!(shown(cx, window, "diff-base-ref-menu"));
        press(cx, window, "down");
        press(cx, window, "enter");
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.base_ref.clone()),
            Some("main".to_owned())
        );
        // Tab leaves an open menu and closes it.
        press(cx, window, "enter");
        press(cx, window, "tab");
        assert!(!shown(cx, window, "diff-base-ref-menu"));
        // It went on to refresh; the list's button is the last of the five.
        for _ in 0..4 {
            press(cx, window, "tab");
        }
        press(cx, window, "space");
        assert!(!panel.read_with(cx, |panel, _| panel.file_tree_open));
        press(cx, window, "enter");
        assert!(panel.read_with(cx, |panel, _| panel.file_tree_open));
    }

    #[gpui_kit::test]
    fn turn_request_survives_the_thread_binding_of_a_new_panel(cx: &mut gpui_kit::TestAppContext) {
        let panel = test_panel(cx);
        // The timeline click arrives before the new panel knows its thread.
        panel.update(cx, |panel, cx| {
            panel.open_turn_diff(Some(1), Some("src/a.rs".to_owned()), cx);
        });
        panel.update(cx, |panel, cx| {
            panel.set_thread(Some("thread-1".to_owned()), cx)
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.focus_state()),
            ("Turn 1".to_owned(), Some("src/a.rs".to_owned()))
        );
    }

    #[gpui_kit::test]
    fn turn_request_retargets_a_panel_that_already_has_its_thread(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let panel = test_panel(cx);
        panel.update(cx, |panel, cx| {
            panel.set_thread(Some("thread-1".to_owned()), cx)
        });
        panel.update(cx, |panel, cx| {
            panel.open_turn_diff(Some(3), Some("b.rs".to_owned()), cx);
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.focus_state()),
            ("Turn 3".to_owned(), Some("b.rs".to_owned()))
        );
        panel.update(cx, |panel, cx| panel.open_turn_diff(None, None, cx));
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.focus_state()),
            ("All turns".to_owned(), None)
        );
        // Another thread does not inherit the reveal or the turn.
        panel.update(cx, |panel, cx| {
            panel.open_turn_diff(Some(2), Some("c.rs".to_owned()), cx);
            panel.set_thread(Some("thread-2".to_owned()), cx);
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.focus_state()),
            ("All turns".to_owned(), None)
        );
    }

    #[gpui_kit::test]
    fn turn_card_diffs_only_its_own_turn_after_later_turns_complete(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let panel = test_panel(cx);
        // Diff was opened after turn 1, so the panel's cached checkpoints stop there.
        panel.update(cx, |panel, cx| {
            panel.set_thread(Some("thread-1".to_owned()), cx);
            panel.available_turns = vec![1];
        });
        // Turns 2 and 3 complete; then the reader opens turn 3's card.
        panel.update(cx, |panel, cx| panel.open_turn_diff(Some(3), None, cx));
        let scope = panel.read_with(cx, |panel, _| panel.scope.clone());
        assert_eq!(
            request_scope(&scope, &[1, 2, 3]),
            DiffScope::Turn { from: 2, to: 3 },
            "turn 3's card compares checkpoint 2 with checkpoint 3, not 1 with 3"
        );
        // Other scopes load as they are.
        assert_eq!(
            request_scope(&DiffScope::AllChanges, &[1, 2, 3]),
            DiffScope::AllChanges
        );
        assert_eq!(
            request_scope(&DiffScope::Turn { from: 1, to: 3 }, &[]),
            DiffScope::Turn { from: 1, to: 3 },
            "without fresh checkpoints the request keeps its range"
        );
    }

    #[test]
    fn an_exact_path_wins_over_a_suffix_match() {
        let files = parse_unified_diff(
            "\
diff --git a/apps/web/package.json b/apps/web/package.json
--- a/apps/web/package.json
+++ b/apps/web/package.json
@@ -1,1 +1,1 @@
-a
+b
diff --git a/package.json b/package.json
--- a/package.json
+++ b/package.json
@@ -1,1 +1,1 @@
-c
+d
",
        );
        assert_eq!(find_file_for_path(&files, "package.json"), Some(1));
        assert_eq!(find_file_for_path(&files, "./package.json"), Some(1));
        assert_eq!(find_file_for_path(&files, "web/package.json"), Some(0));
        assert_eq!(
            find_file_for_path(&files, "/repo/apps/web/package.json"),
            Some(0)
        );
    }

    #[gpui_kit::test]
    fn a_replaced_binary_loses_its_viewed_mark(cx: &mut gpui_kit::TestAppContext) {
        let binary = |hashes: &str| {
            parse_unified_diff(&format!(
                "diff --git a/img.png b/img.png\nindex {hashes} 100644\nBinary files a/img.png and b/img.png differ\n"
            ))
        };
        let panel = test_panel(cx);
        panel.update(cx, |panel, _| {
            panel.install_files(binary("1111111..2222222"), "turn".to_owned(), None);
            panel.toggle_viewed(0);
        });
        let viewed = |panel: &DiffPanel| {
            let DiffLoadState::Loaded(files) = &panel.state else {
                panic!("files are loaded");
            };
            panel.is_viewed(0, &files[0])
        };
        assert!(panel.read_with(cx, |panel, _| viewed(panel)));
        // The same scope refreshes with the same bytes: the mark stays.
        panel.update(cx, |panel, _| {
            panel.install_files(binary("1111111..2222222"), "turn".to_owned(), None);
        });
        assert!(panel.read_with(cx, |panel, _| viewed(panel)));
        // The agent replaces the image: the diff is again "Binary files differ", with new blobs.
        panel.update(cx, |panel, _| {
            panel.install_files(binary("1111111..3333333"), "turn".to_owned(), None);
        });
        assert!(
            !panel.read_with(cx, |panel, _| viewed(panel)),
            "a binary with new content is not viewed"
        );

        // Among many files a refresh drops only the changed one's mark, and another base has none.
        let marked = |cx: &mut gpui_kit::TestAppContext| -> Vec<usize> {
            viewed_files(cx, &panel)
                .into_iter()
                .enumerate()
                .filter_map(|(index, viewed)| viewed.then_some(index))
                .collect()
        };
        let main = viewed_scope_key(&DiffScope::Branch, Some("main"), Some("main"));
        let next = viewed_scope_key(&DiffScope::Branch, Some("next"), Some("next"));
        panel.update(cx, |panel, _| {
            load(panel, &large_patch(100, None), &main);
            for index in [0, 30, 299] {
                panel.toggle_viewed(index);
            }
        });
        assert_eq!(marked(cx), [0, 30, 299]);
        panel.update(cx, |panel, _| {
            load(panel, &large_patch(100, Some(10)), &main);
        });
        assert_eq!(marked(cx), [0, 299], "file 30 is the changed one");
        panel.update(cx, |panel, _| {
            load(panel, &large_patch(100, Some(10)), &next);
        });
        assert!(marked(cx).is_empty(), "the same files against another base");
        panel.update(cx, |panel, _| panel.toggle_viewed(1));
        panel.update(cx, |panel, _| {
            load(panel, &large_patch(100, Some(10)), &main);
        });
        assert_eq!(marked(cx), [0, 299], "each base has its own marks");
    }

    #[test]
    fn viewed_scope_key_separates_scopes_and_base_branches() {
        let branch = |base: Option<&str>, resolved: Option<&str>| {
            viewed_scope_key(&DiffScope::Branch, base, resolved)
        };
        let keys = [
            branch(None, None),
            branch(None, Some("main")),
            branch(None, Some("auto")),
            branch(None, Some("next")),
            branch(Some("main"), Some("main")),
            branch(Some("auto"), Some("auto")),
            branch(Some("automatic:main"), Some("automatic:main")),
        ];
        let distinct: std::collections::HashSet<_> = keys.iter().collect();
        assert_eq!(distinct.len(), keys.len(), "{keys:?}");
        assert!(is_same_choice(&keys[1], &keys[3]), "both automatic");
        assert!(!is_same_choice(&keys[1], &keys[4]));
        assert_ne!(
            viewed_scope_key(&DiffScope::WorkingTree, None, None),
            viewed_scope_key(&DiffScope::AllChanges, None, None)
        );
        assert_ne!(
            viewed_scope_key(&DiffScope::Turn { from: 0, to: 1 }, None, None),
            viewed_scope_key(&DiffScope::Turn { from: 1, to: 2 }, None, None)
        );
    }

    #[test]
    fn file_fingerprint_changes_only_with_the_diff_content() {
        let files = parse_unified_diff(THREE_FILE_PATCH);
        let again = parse_unified_diff(THREE_FILE_PATCH);
        assert_eq!(file_fingerprint(&files[0]), file_fingerprint(&again[0]));
        assert_ne!(file_fingerprint(&files[0]), file_fingerprint(&files[2]));
        let edited = parse_unified_diff(&THREE_FILE_PATCH.replace("+new", "+newer"));
        assert_ne!(file_fingerprint(&files[0]), file_fingerprint(&edited[0]));
        assert_eq!(file_fingerprint(&files[2]), file_fingerprint(&edited[2]));
    }

    #[test]
    fn pair_split_diff_rows_aligns_removed_and_added_blocks() {
        let lines = vec![
            DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(1),
                new_line: Some(1),
                text: "a".to_owned(),
            },
            DiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(2),
                new_line: None,
                text: "old1".to_owned(),
            },
            DiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(3),
                new_line: None,
                text: "old2".to_owned(),
            },
            DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(2),
                text: "new1".to_owned(),
            },
            DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(4),
                new_line: Some(3),
                text: "b".to_owned(),
            },
            DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(4),
                text: "new2".to_owned(),
            },
        ];
        assert_eq!(
            pair_split_diff_rows(&lines),
            vec![
                (Some(0), Some(0)),
                (Some(1), Some(3)),
                (Some(2), None),
                (Some(4), Some(4)),
                (None, Some(5)),
            ]
        );
    }

    /// A contents reader the test answers by hand, recording every request.
    #[derive(Default)]
    struct FakeConnServer {
        requests: std::cell::RefCell<Vec<conn_contract::PullRequestDiffFileContentsInput>>,
        replies: std::cell::RefCell<
            Vec<
                futures::channel::oneshot::Sender<
                    Result<conn_contract::ReviewDiffFileContentsResult, PullRequestDiffError>,
                >,
            >,
        >,
    }

    impl FakeConnServer {
        fn loader(self: &Rc<Self>) -> PullRequestContentsLoader {
            let conn_server = Rc::clone(self);
            PullRequestContentsLoader::new(move |input| {
                conn_server.requests.borrow_mut().push(input);
                let (tx, rx) = futures::channel::oneshot::channel();
                conn_server.replies.borrow_mut().push(tx);
                Box::pin(async move {
                    rx.await
                        .unwrap_or_else(|_| Err(PullRequestDiffError::Failed("dropped".into())))
                })
            })
        }

        fn answer(
            &self,
            index: usize,
            reply: Result<conn_contract::ReviewDiffFileContentsResult, PullRequestDiffError>,
        ) {
            let tx = {
                let mut replies = self.replies.borrow_mut();
                let (tx, _) = futures::channel::oneshot::channel();
                std::mem::replace(&mut replies[index], tx)
            };
            let _ = tx.send(reply);
        }

        fn request_count(&self) -> usize {
            self.requests.borrow().len()
        }
    }

    fn contents(old: &str, new: &str) -> conn_contract::ReviewDiffFileContentsResult {
        conn_contract::ReviewDiffFileContentsResult {
            old_contents: old.to_owned(),
            new_contents: new.to_owned(),
        }
    }

    fn pr_source() -> PullRequestDiffSource {
        PullRequestDiffSource {
            environment_id: "env-conn-server".to_owned(),
            project_id: "project-conn".to_owned(),
            host: "github.com".to_owned(),
            expected_account_id: Some("acct-1".to_owned()),
            repository: "nckrtl/conn".to_owned(),
            number: 715,
            base_sha: "1".repeat(40),
            head_sha: "2".repeat(40),
            change_type: conn_contract::ReviewDiffChangeType::Change,
            old_path: "src/lib.rs".to_owned(),
            new_path: "src/lib.rs".to_owned(),
            binary: false,
        }
    }

    fn active_panel(cx: &mut gpui_kit::TestAppContext) -> gpui_kit::Entity<DiffPanel> {
        let panel = test_panel(cx);
        panel.update(cx, |panel, cx| panel.set_active(true, cx));
        panel
    }

    fn loaded_files(panel: &DiffPanel) -> Option<Rc<[DiffFile]>> {
        match &panel.state {
            DiffLoadState::Loaded(files) => Some(Rc::clone(files)),
            _ => None,
        }
    }

    fn error_text(panel: &DiffPanel) -> Option<String> {
        match &panel.state {
            DiffLoadState::Error(err) => Some(err.clone()),
            _ => None,
        }
    }

    #[gpui_kit::test]
    fn open_pull_request_code_loads_without_a_thread_workspace_or_connection(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let conn_server = Rc::new(FakeConnServer::default());
        // No thread, no workspace and no thread connection: the local guard would show Empty.
        let panel = active_panel(cx);
        panel
            .update(cx, |panel, cx| {
                panel.open_pull_request_diff(pr_source(), conn_server.loader(), cx)
            })
            .expect("a full revision pair opens");
        assert!(matches!(
            panel.read_with(cx, |panel, _| panel.state.clone()),
            DiffLoadState::Loading
        ));
        let request = conn_server.requests.borrow()[0].clone();
        assert_eq!(request.base_sha.as_deref(), Some("1".repeat(40).as_str()));
        assert_eq!(request.head_sha.as_deref(), Some("2".repeat(40).as_str()));
        assert_eq!(request.project_id, "project-conn");
        assert_eq!(request.repository, "nckrtl/conn");
        assert_eq!(request.number, 715);
        assert_eq!(request.allow_stale, Some(false));

        conn_server.answer(0, Ok(contents("keep\nold\n", "keep\nnew\n")));
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            let files = loaded_files(panel).expect("loaded");
            assert_eq!(files.len(), 1);
            assert_eq!((files[0].additions, files[0].deletions), (1, 1));
            assert_eq!(panel.scope_label(), "PR #715");
            assert!(panel.workspace_root.is_none() && panel.thread_id.is_none());
            assert!(panel.connection.is_none(), "no local connection was used");
            assert!(
                panel
                    .rows
                    .iter()
                    .any(|row| matches!(row, DiffRow::Line { .. }))
            );
        });
        // The same native rows render side by side.
        panel.update(cx, |panel, cx| panel.toggle_view_mode(cx));
        panel.read_with(cx, |panel, _| {
            assert!(
                panel
                    .rows
                    .iter()
                    .any(|row| matches!(row, DiffRow::Split { .. }))
            );
        });
    }

    #[gpui_kit::test]
    fn pull_request_diff_renders_in_a_window_in_both_views(cx: &mut gpui_kit::TestAppContext) {
        let conn_server = Rc::new(FakeConnServer::default());
        let (window, entity) = cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
            let tokens = Tokens::derive(&theme);
            gpui_kit::open_window(Default::default(), cx, |_, cx| {
                cx.new(|_| DiffPanel::new(tokens, None))
            })
            .expect("test window opens")
        });
        entity.update(cx, |panel, cx| {
            panel.set_active(true, cx);
            panel
                .open_pull_request_diff(pr_source(), conn_server.loader(), cx)
                .expect("opens");
        });
        conn_server.answer(0, Ok(contents("fn a() {}\n", "fn b() {}\n")));
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .expect("renders");
        entity.update(cx, |panel, cx| panel.toggle_view_mode(cx));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("diff-scope-trigger").bounds().size.width > px(0.0));
        })
        .expect("renders split");
    }

    #[gpui_kit::test]
    fn a_stale_pull_request_reply_never_replaces_a_newer_one(cx: &mut gpui_kit::TestAppContext) {
        let conn_server = Rc::new(FakeConnServer::default());
        let panel = active_panel(cx);
        let first = pr_source();
        let mut moved = pr_source();
        moved.head_sha = "3".repeat(40);
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_diff(first, conn_server.loader(), cx)
                .expect("opens");
            // The caller retargets to the pull request's newer revision before the reply.
            panel
                .open_pull_request_diff(moved.clone(), conn_server.loader(), cx)
                .expect("opens");
        });
        assert_eq!(conn_server.request_count(), 2);
        conn_server.answer(1, Ok(contents("a\n", "newest\n")));
        cx.run_until_parked();
        // The first revision's late reply is dropped.
        conn_server.answer(0, Ok(contents("a\n", "stale\n")));
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            let files = loaded_files(panel).expect("loaded");
            let texts: Vec<_> = files[0].hunks[0]
                .lines
                .iter()
                .map(|l| l.text.as_str())
                .collect();
            assert!(
                texts.contains(&"newest") && !texts.contains(&"stale"),
                "{texts:?}"
            );
            assert_eq!(panel.pull_request_source(), Some(&moved));
        });

        // A refresh's older reply is dropped too, even for the same comparison.
        panel.update(cx, |panel, cx| panel.reload(cx));
        panel.update(cx, |panel, cx| panel.reload(cx));
        conn_server.answer(3, Ok(contents("a\n", "fresh\n")));
        cx.run_until_parked();
        conn_server.answer(2, Ok(contents("a\n", "older\n")));
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            let files = loaded_files(panel).expect("loaded");
            assert_eq!(
                files[0].hunks[0].lines.last().map(|l| l.text.as_str()),
                Some("fresh")
            );
        });
    }

    #[gpui_kit::test]
    fn changed_revisions_and_partial_pairs_are_refused(cx: &mut gpui_kit::TestAppContext) {
        let conn_server = Rc::new(FakeConnServer::default());
        let panel = active_panel(cx);
        for edit in [
            (|s: &mut PullRequestDiffSource| s.head_sha = "abc1234".to_owned())
                as fn(&mut PullRequestDiffSource),
            |s| s.base_sha = String::new(),
            |s| s.project_id = String::new(),
        ] {
            let mut source = pr_source();
            edit(&mut source);
            let refused = panel.update(cx, |panel, cx| {
                panel.open_pull_request_diff(source, conn_server.loader(), cx)
            });
            assert!(refused.is_err());
        }
        assert_eq!(conn_server.request_count(), 0, "nothing was read");
        assert!(panel.read_with(cx, |panel, _| panel.pull_request_source().is_none()));

        // Conn Server reports that the pull request moved past the bound pair.
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_diff(pr_source(), conn_server.loader(), cx)
                .expect("opens");
        });
        conn_server.answer(
            0,
            Err(PullRequestDiffError::RevisionChanged(
                "The pull request changed. Reload it first.".into(),
            )),
        );
        cx.run_until_parked();
        let err = panel
            .read_with(cx, |panel, _| error_text(panel))
            .expect("error");
        assert!(err.contains("pull request changed"), "{err}");
    }

    #[gpui_kit::test]
    fn access_denial_shows_an_error_and_no_contents(cx: &mut gpui_kit::TestAppContext) {
        let conn_server = Rc::new(FakeConnServer::default());
        let panel = active_panel(cx);
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_diff(pr_source(), conn_server.loader(), cx)
                .expect("opens");
        });
        let denied = PullRequestDiffError::from_client(&conn_client::ClientError::Rpc(json!([{
            "_tag": "Fail",
            "error": {
                "_tag": "EnvironmentAuthorizationError",
                "message": "This environment may not read pull requests.",
                "requiredScope": "read",
            },
        }])));
        conn_server.answer(0, Err(denied));
        cx.run_until_parked();
        let err = panel
            .read_with(cx, |panel, _| error_text(panel))
            .expect("error");
        assert!(err.starts_with("Access denied."), "{err}");
        assert!(panel.read_with(cx, |panel, _| panel.rows.is_empty()));
    }

    #[gpui_kit::test]
    fn removed_renamed_and_binary_files_keep_their_states(cx: &mut gpui_kit::TestAppContext) {
        let conn_server = Rc::new(FakeConnServer::default());
        let panel = active_panel(cx);

        // A file no longer in the pull request.
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_diff(pr_source(), conn_server.loader(), cx)
                .expect("opens");
        });
        conn_server.answer(
            0,
            Err(PullRequestDiffError::FileNotFound(
                "This file is not part of the change request.".into(),
            )),
        );
        cx.run_until_parked();
        assert!(
            panel
                .read_with(cx, |panel, _| error_text(panel))
                .is_some_and(|e| e.contains("not part of the change request"))
        );

        // A pure rename keeps both paths and shows its no-lines notice.
        let mut rename = pr_source();
        rename.change_type = conn_contract::ReviewDiffChangeType::RenamePure;
        rename.new_path = "src/moved.rs".to_owned();
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_diff(rename, conn_server.loader(), cx)
                .expect("opens");
        });
        conn_server.answer(1, Ok(contents("same\n", "same\n")));
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            let files = loaded_files(panel).expect("loaded");
            assert_eq!(files[0].display_path, "src/lib.rs -> src/moved.rs");
            assert!(panel.rows.contains(&DiffRow::Notice {
                file: 0,
                kind: NoticeKind::NoLines
            }));
        });

        // A deleted file is all removals at the base path.
        let mut deleted = pr_source();
        deleted.change_type = conn_contract::ReviewDiffChangeType::Deleted;
        deleted.new_path = String::new();
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_diff(deleted, conn_server.loader(), cx)
                .expect("opens");
        });
        conn_server.answer(2, Ok(contents("gone\n", "")));
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            let files = loaded_files(panel).expect("loaded");
            assert_eq!(
                (files[0].new_path.as_deref(), files[0].deletions),
                (None, 1)
            );
        });

        // A binary file is shown as such without reading its bytes.
        let mut binary = pr_source();
        binary.binary = true;
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_diff(binary, conn_server.loader(), cx)
                .expect("opens");
        });
        assert_eq!(conn_server.request_count(), 3);
        panel.read_with(cx, |panel, _| {
            assert!(panel.rows.contains(&DiffRow::Notice {
                file: 0,
                kind: NoticeKind::Binary
            }));
        });
    }

    #[gpui_kit::test]
    fn closing_the_pull_request_restores_the_local_scopes(cx: &mut gpui_kit::TestAppContext) {
        let conn_server = Rc::new(FakeConnServer::default());
        let panel = active_panel(cx);
        panel.update(cx, |panel, cx| {
            panel.set_thread(Some("thread-1".to_owned()), cx);
            panel
                .open_pull_request_diff(pr_source(), conn_server.loader(), cx)
                .expect("opens");
        });
        conn_server.answer(0, Ok(contents("a\n", "b\n")));
        cx.run_until_parked();
        // Selecting another thread does not silently retarget the pull request.
        panel.update(cx, |panel, cx| {
            panel.set_thread(Some("thread-2".to_owned()), cx);
            panel.set_workspace_root(Some("/work".to_owned()), cx);
        });
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.pull_request_source(), Some(&pr_source()));
            assert!(loaded_files(panel).is_some());
            assert_eq!(panel.scope_label(), "PR #715");
        });
        assert_eq!(conn_server.request_count(), 1);

        panel.update(cx, |panel, cx| panel.close_pull_request_diff(cx));
        panel.read_with(cx, |panel, _| {
            assert!(panel.pull_request_source().is_none());
            assert_eq!(panel.thread_id.as_deref(), Some("thread-2"));
            // The thread switch reset the local scope as it does without a pull request.
            assert_eq!(panel.scope_label(), "All turns");
            // The local reload ran: with no connection it reports that, not the PR.
            assert!(error_text(panel).is_some_and(|e| e.contains("Not connected")));
        });

        // A turn request also leaves the pull request.
        panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_diff(pr_source(), conn_server.loader(), cx)
                .expect("opens");
            panel.open_turn_diff(Some(1), None, cx);
        });
        assert!(panel.read_with(cx, |panel, _| panel.pull_request_source().is_none()));
    }

    #[test]
    fn diff_scope_labels_and_git_classification_match_conn() {
        assert_eq!(DiffScope::Branch.label(), "Changes");
        assert!(DiffScope::Branch.is_git_scope());
        assert_eq!(DiffScope::WorkingTree.label(), "Uncommitted");
        assert!(DiffScope::WorkingTree.is_git_scope());
        assert_eq!(
            DiffScope::Commit {
                sha: "abcdef123456".to_owned(),
                subject: String::new(),
            }
            .label(),
            "Commit abcdef1"
        );
        assert_eq!(
            DiffScope::Commit {
                sha: "abcdef123456".to_owned(),
                subject: "feat(diff): add scopes".to_owned(),
            }
            .label(),
            "feat(diff): add scopes"
        );
        assert!(!DiffScope::AllChanges.is_git_scope());
        assert_eq!(DiffScope::AllChanges.label(), "All turns");
        assert_eq!(DiffScope::Turn { from: 1, to: 2 }.label(), "Turn 2");
    }
}
