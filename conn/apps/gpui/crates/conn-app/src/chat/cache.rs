//! Per-entry timeline row cache, flat virtual-list items, and turn TOC index.
//!
//! Designed for arbitrarily large threads (thousands of items):
//! - Assistant Markdown is parsed **lazily** on first render of a visible row
//!   rather than eagerly on `set_thread`, and reused across streaming updates
//!   whenever `(id, markdown)` is unchanged.
//! - Consecutive `Thinking` / `Tool` rows are pre-grouped into flat [`VirtualItem`]
//!   slots so GPUI's virtualized `list(ListState, ...)` renders in O(viewport).
//! - A lightweight [`TocEntry`] outline (one entry per user turn) is built in the
//!   same pass for the side message tracker and instant random-access jumps.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use conn_state::{EntryTiming, ItemStatus, TimelineEntry, TurnCheckpointSummary};

use super::markdown::{MarkdownBlock, parse_markdown};

/// Maximum characters stored for a single-line TOC turn preview.
const TOC_PREVIEW_MAX_CHARS: usize = 96;

/// One queued message, as the tray above the composer shows it.
#[derive(Clone, Copy, Debug)]
pub(super) struct QueuedRunRef<'a> {
    /// The timeline entry id.
    pub(super) id: &'a str,
    /// The queued run, which the queue commands name. Empty for an optimistic placeholder the
    /// server has not confirmed yet.
    pub(super) run_id: &'a str,
    pub(super) text: &'a str,
    pub(super) attachment_count: usize,
}

/// One cached timeline row ready for virtualized rendering.
#[derive(Clone, Debug)]
pub(super) struct CachedRow {
    pub(super) entry: TimelineEntry,
    /// Lazily parsed Markdown blocks for `TimelineEntry::Assistant`; `None` until
    /// that row actually enters the virtualized viewport.
    blocks: RefCell<Option<Arc<[MarkdownBlock]>>>,
    /// Cached FNV-1a fingerprint for `VirtualItem::Card::stable_key` so unchanged cards do not
    /// re-run `format!("{entry:?}")` on every streaming token.
    card_hash: std::cell::Cell<Option<u64>>,
}

impl CachedRow {
    fn new(entry: TimelineEntry, blocks: Option<Arc<[MarkdownBlock]>>) -> Self {
        Self {
            entry,
            blocks: RefCell::new(blocks),
            card_hash: std::cell::Cell::new(None),
        }
    }

    fn card_hash(&self) -> u64 {
        if let Some(hash) = self.card_hash.get() {
            return hash;
        }
        let hash = fnv1a64(format!("{:?}", self.entry).as_bytes());
        self.card_hash.set(Some(hash));
        hash
    }

    /// Returns parsed Markdown blocks for an assistant entry, parsing and caching
    /// on first access. Returns an empty slice for non-assistant entries.
    pub(super) fn markdown_blocks(&self) -> Arc<[MarkdownBlock]> {
        let TimelineEntry::Assistant { markdown, .. } = &self.entry else {
            return Arc::from([]);
        };
        if let Some(existing) = self.blocks.borrow().as_ref() {
            return Arc::clone(existing);
        }
        let parsed: Arc<[MarkdownBlock]> = Arc::from(parse_markdown(markdown));
        *self.blocks.borrow_mut() = Some(Arc::clone(&parsed));
        parsed
    }

    /// Returns whether parsed Markdown blocks are already cached for this row.
    #[cfg(any(test, feature = "automation"))]
    pub(super) fn has_parsed_markdown(&self) -> bool {
        self.blocks.borrow().is_some()
    }
}

/// One flat row in GPUI's virtualized `ListState`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum VirtualItem {
    LoadEarlier {
        loading: bool,
    },
    User {
        row_idx: usize,
        grouped_with_previous: bool,
        grouped_with_next: bool,
    },
    Assistant {
        row_idx: usize,
        followed_by_work: bool,
        /// Show Conn's hover meta bar (Copy, Fork, timestamp): the run's terminal assistant
        /// message once the run no longer streams (`terminalAssistantMessageIds`).
        show_meta: bool,
        /// Reserve the `28px` meta-bar height on a live terminal assistant row (invisible and
        /// non-interactive until `TurnComplete`) so `streaming -> done` has `0px` layout shift.
        reserve_meta: bool,
    },
    WorkGroup {
        id: String,
        row_start: usize,
        row_end: usize,
        /// True when the group directly follows a steer message (`Continued for ...`).
        continues_steer: bool,
    },
    /// Unified live working block (`"Working for …"` plus compact 1-or-2-row chain of thought
    /// and activity, or expanded live steps). Replaces the separate `Working` + live `WorkGroup`
    /// items so height is deterministic from state and never flickers.
    LiveTail {
        /// Group id once a trailing work group exists (`work-group-{first_id}`), else `None`.
        id: Option<String>,
        row_start: usize,
        row_end: usize,
        /// Still-running tool from an earlier folded group in this turn (e.g. a waiting
        /// `schedule` timer that outlived an interim assistant reply).
        active_tool_row: Option<usize>,
        /// True when the trailing work group directly follows a steer message.
        continues_steer: bool,
    },
    /// Non-interactive trailing clearance item carrying `END_GAP_PX + composer_occlusion`.
    /// No content item's height depends on being last.
    EndSpacer,
    Approval {
        row_idx: usize,
    },
    /// An interactive or link card: user input request, secret request, proposed plan, or
    /// subagent.
    Card {
        row_idx: usize,
    },
    /// A `propose_orbit_task_brief` tool row whose validated proposal the thread holds. It never
    /// folds into a [`Self::WorkGroup`], and it is never an Orbit task card. `fingerprint`
    /// changes with what the card shows (the proposal and any open edit), so the list measures
    /// it again.
    BriefProposal {
        row_idx: usize,
        fingerprint: u64,
    },
    Notice {
        row_idx: usize,
    },
    ChangedFiles {
        run_id: String,
        summary: TurnCheckpointSummary,
    },
    /// The worktree setup card: where a new worktree's setup stands. `fingerprint` changes with
    /// what the card shows, so the list measures it again.
    WorktreeSetup {
        fingerprint: u64,
    },
}

impl VirtualItem {
    /// Source entries covered by this list item, excluding synthetic rows.
    pub(super) fn rows(&self) -> Option<std::ops::Range<usize>> {
        match self {
            Self::User { row_idx, .. }
            | Self::Assistant { row_idx, .. }
            | Self::Approval { row_idx }
            | Self::Card { row_idx }
            | Self::BriefProposal { row_idx, .. }
            | Self::Notice { row_idx } => Some(*row_idx..*row_idx + 1),
            Self::WorkGroup {
                row_start, row_end, ..
            } => Some(*row_start..*row_end),
            Self::LiveTail {
                row_start, row_end, ..
            } if row_start < row_end => Some(*row_start..*row_end),
            _ => None,
        }
    }

    /// Stable identity of the underlying row/control, independent of streaming content length,
    /// active/settled state, or neighboring spacing (`next_lead`). Used to preserve measured
    /// `size_hint`s via `ListState::remeasure_items` when an adjacent item is inserted or removed.
    pub(super) fn identity_key(&self, rows: &[CachedRow]) -> String {
        match self {
            Self::LoadEarlier { .. } => "load-earlier".to_owned(),
            Self::User { row_idx, .. } => format!("u:{}", rows[*row_idx].entry.id()),
            Self::Assistant { row_idx, .. } => format!("a:{}", rows[*row_idx].entry.id()),
            Self::WorkGroup { id, .. } => format!("w:{id}"),
            Self::LiveTail { id: Some(id), .. } => format!("w:{id}"),
            Self::LiveTail { id: None, .. } => "live".to_owned(),
            Self::EndSpacer => "end".to_owned(),
            Self::Approval { row_idx } => format!("ap:{}", rows[*row_idx].entry.id()),
            Self::Card { row_idx } => format!("c:{}", rows[*row_idx].entry.id()),
            Self::Notice { row_idx } => format!("n:{}", rows[*row_idx].entry.id()),
            Self::BriefProposal { row_idx, .. } => format!("bp:{}", rows[*row_idx].entry.id()),
            Self::ChangedFiles { run_id, .. } => format!("cf:{run_id}"),
            Self::WorktreeSetup { .. } => "worktree-setup".to_owned(),
        }
    }

    /// Stable layout key used to detect height-affecting changes.
    pub(super) fn stable_key(&self, rows: &[CachedRow]) -> String {
        match self {
            Self::LoadEarlier { loading } => format!("load-earlier:{}", *loading as u8),
            Self::User {
                row_idx,
                grouped_with_previous,
                grouped_with_next,
            } => format!(
                "u:{}:{}:{}",
                rows[*row_idx].entry.id(),
                *grouped_with_previous as u8,
                *grouped_with_next as u8
            ),
            Self::Assistant {
                row_idx,
                followed_by_work,
                show_meta,
                reserve_meta,
            } => {
                let (id, hash, streaming, status) = match &rows[*row_idx].entry {
                    TimelineEntry::Assistant {
                        id,
                        markdown,
                        streaming,
                        status,
                        ..
                    } => (
                        id.as_str(),
                        fnv1a64(markdown.as_bytes()),
                        *streaming,
                        Some(*status),
                    ),
                    other => (other.id(), 0, false, None),
                };
                format!(
                    "a:{id}:{hash:016x}:{}:{streaming}:{status:?}:{}:{}",
                    *followed_by_work as u8, *show_meta as u8, *reserve_meta as u8
                )
            }
            Self::WorkGroup {
                id,
                row_start,
                row_end,
                continues_steer,
            } => format!(
                "w:{id}:{}:{}:{}",
                row_end - row_start,
                rows[*row_end - 1].entry.id(),
                *continues_steer as u8
            ),
            Self::LiveTail {
                id,
                row_start,
                row_end,
                ..
            } => {
                let has_thought = (*row_start < *row_end)
                    && rows[*row_start..*row_end].iter().any(|row| {
                        matches!(
                            &row.entry,
                            TimelineEntry::Thinking { text, .. }
                                if super::work_rows::live_thought_preview(text).is_some()
                        )
                    });
                format!("live:{}:{}", id.as_deref().unwrap_or(""), has_thought as u8)
            }
            Self::EndSpacer => "end".to_owned(),
            Self::Approval { row_idx } => format!("ap:{}", rows[*row_idx].entry.id()),
            // Cards change shape with their status, answers, or streamed body.
            Self::Card { row_idx } => {
                let row = &rows[*row_idx];
                format!("c:{}:{:016x}", row.entry.id(), row.card_hash())
            }
            Self::Notice { row_idx } => format!("n:{}", rows[*row_idx].entry.id()),
            Self::BriefProposal {
                row_idx,
                fingerprint,
            } => format!("bp:{}:{fingerprint:016x}", rows[*row_idx].entry.id()),
            Self::ChangedFiles { run_id, summary } => format!(
                "cf:{run_id}:{}:{}:{}:{}",
                summary.file_count,
                summary.additions,
                summary.deletions,
                summary.files.len()
            ),
            Self::WorktreeSetup { fingerprint } => format!("worktree-setup:{fingerprint:016x}"),
        }
    }

    /// Returns whether this virtual item contains an expandable entry/group matching `target_id`.
    pub(super) fn contains_expandable_id(&self, target_id: &str, rows: &[CachedRow]) -> bool {
        match self {
            Self::User { row_idx, .. } => {
                let id = rows[*row_idx].entry.id();
                target_id == id || target_id == format!("agent-msg-{id}")
            }
            Self::Assistant { row_idx, .. } => {
                let id = rows[*row_idx].entry.id();
                target_id == id || target_id.starts_with(&format!("{id}:"))
            }
            Self::WorkGroup {
                id,
                row_start,
                row_end,
                ..
            } => {
                target_id == id
                    || rows[*row_start..*row_end]
                        .iter()
                        .any(|r| r.entry.id() == target_id)
            }
            Self::LiveTail {
                id,
                row_start,
                row_end,
                ..
            } => {
                id.as_deref() == Some(target_id)
                    || (*row_start < *row_end
                        && rows[*row_start..*row_end]
                            .iter()
                            .any(|r| r.entry.id() == target_id))
            }
            Self::Approval { row_idx } | Self::Notice { row_idx } => {
                rows[*row_idx].entry.id() == target_id
            }
            Self::Card { row_idx } | Self::BriefProposal { row_idx, .. } => {
                let id = rows[*row_idx].entry.id();
                target_id == id || target_id.starts_with(&format!("{id}:"))
            }
            Self::ChangedFiles { run_id, .. } => {
                target_id.strip_prefix("changed-files:") == Some(run_id.as_str())
            }
            Self::LoadEarlier { .. } | Self::WorktreeSetup { .. } | Self::EndSpacer => false,
        }
    }
}

/// One user-turn marker for the left-edge TimelineMinimap / TOC rail.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct TocEntry {
    /// 1-based user turn number.
    pub(crate) turn_number: usize,
    /// Index in [`RowCache::items`] / GPUI `ListState` to jump to.
    #[serde(skip)]
    pub(crate) item_index: usize,
    /// Contract entry id of the user prompt starting this turn.
    pub(crate) entry_id: String,
    /// Single-line truncated prompt preview.
    pub(crate) preview: String,
    /// Optional short plain-text excerpt of the turn's assistant reply (for minimap hover card).
    pub(crate) assistant_preview: Option<String>,
    /// Whether this turn was initiated by an agent prompt rather than the human user.
    pub(crate) is_agent_prompt: bool,
    /// Whether the turn produced a git checkpoint with changed files.
    pub(crate) has_checkpoint: bool,
    /// Whether any notice/tool in this turn failed.
    pub(crate) has_error: bool,
}

#[derive(Debug)]
pub(crate) struct ThreadOutline {
    pub(crate) markers: Vec<TocEntry>,
    pub(super) by_id: std::collections::HashMap<String, usize>,
}

impl ThreadOutline {
    pub(crate) fn new(markers: Vec<TocEntry>) -> Self {
        let by_id = markers
            .iter()
            .enumerate()
            .map(|(i, m)| (m.entry_id.clone(), i))
            .collect();
        Self { markers, by_id }
    }
}

/// Summary of work performed during [`RowCache::sync`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SyncStats {
    pub(super) total: usize,
    pub(super) reused: usize,
    pub(super) invalidated: usize,
    /// Start index in the virtual list where changes begin (`ListState::splice`).
    pub(super) splice_start: usize,
    /// Exclusive end index in the previous virtual list where changes end.
    pub(super) splice_old_end: usize,
    /// Exclusive end index in the new virtual list where changes end.
    pub(super) splice_new_end: usize,
    /// Leading items inside `splice_start..splice_old_end` whose underlying identity matches
    /// `splice_start..splice_new_end`, so they can be updated with `remeasure_items` (keeping
    /// their measured `size_hint`) instead of being reset to 0px by `splice`.
    pub(super) remeasure_prefix: usize,
    /// Trailing items inside `splice_start..splice_old_end` whose underlying identity matches
    /// the tail of `splice_start..splice_new_end`, so they can also keep their `size_hint`.
    pub(super) remeasure_suffix: usize,
    /// Signed shift in virtual-item count above the unchanged tail when items are prepended
    /// (used to keep the user's viewport anchored when older history pages arrive).
    pub(super) prepended_delta: isize,
    /// Previous virtual item count before this sync.
    pub(super) old_item_count: usize,
    /// New virtual item count after this sync.
    pub(super) new_item_count: usize,
}

fn is_work_entry(entry: &TimelineEntry) -> bool {
    matches!(
        entry,
        TimelineEntry::Thinking { .. } | TimelineEntry::Tool { .. }
    )
}

/// The task title for a delegated-task id: the matching `Subagent` row's title.
pub(super) fn delegated_task_title(rows: &[CachedRow], id: &str) -> Option<String> {
    rows.iter().find_map(|row| match &row.entry {
        TimelineEntry::Subagent {
            id: task_id,
            child_thread_id,
            title,
            ..
        } if task_id == id || child_thread_id.as_deref() == Some(id) => Some(title.clone()),
        _ => None,
    })
}

/// Agent-written text with delegated-task ids swapped for the task title (never the node id).
pub(super) fn humanize_task_ids<'a>(
    rows: &[CachedRow],
    text: &'a str,
) -> std::borrow::Cow<'a, str> {
    conn_state::conn_tools::humanize_delegated_task_ids(text, &|id| delegated_task_title(rows, id))
}

fn single_line_preview(text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Message");
    let mut out = String::new();
    for (count, ch) in first.chars().enumerate() {
        if count >= TOC_PREVIEW_MAX_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn approx_text_lines(text: &str, chars_per_line: usize) -> f32 {
    let mut lines = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines = lines.saturating_add(trimmed.len().div_ceil(chars_per_line).max(1));
        }
    }
    lines.max(1) as f32
}

fn assistant_excerpt(markdown: &str) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    const MAX_EXCERPT_CHARS: usize = 160;
    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches('#')
            .trim_start_matches('-')
            .trim_start_matches('*')
            .trim()
            .replace("**", "")
            .replace('`', "");
        if cleaned.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
            chars += 1;
        }
        for ch in cleaned.chars() {
            if chars >= MAX_EXCERPT_CHARS {
                out.push('…');
                return out;
            }
            out.push(ch);
            chars += 1;
        }
    }
    out
}

/// Ordered cache of timeline rows, virtual list items, and turn TOC markers.
#[derive(Debug, Default)]
pub(super) struct RowCache {
    prompt_positions: Vec<usize>,
    rows: Vec<CachedRow>,
    items: Vec<VirtualItem>,
    item_keys: Vec<String>,
    item_identities: Vec<String>,
    toc: Vec<TocEntry>,
    /// The worktree setup card's fingerprint while the card shows.
    worktree_setup: Option<u64>,
    /// Tool rows that show a brief proposal card, by entry id, with the card's fingerprint.
    brief_proposals: HashMap<String, u64>,
}

impl RowCache {
    /// Returns the ordered cached rows.
    pub(super) fn rows(&self) -> &[CachedRow] {
        &self.rows
    }

    /// Returns the flat virtualized list items (`0..items.len()`).
    pub(super) fn items(&self) -> &[VirtualItem] {
        &self.items
    }

    /// Returns the lightweight turn TOC outline.
    pub(super) fn toc(&self) -> &[TocEntry] {
        &self.toc
    }

    /// The queued messages, in delivery order. They are not timeline items: the tray above the
    /// composer draws them.
    pub(super) fn queued_runs(&self) -> impl Iterator<Item = QueuedRunRef<'_>> {
        self.rows.iter().filter_map(|row| match &row.entry {
            TimelineEntry::QueuedUser {
                id,
                run_id,
                text,
                attachments,
                ..
            } => Some(QueuedRunRef {
                id,
                run_id,
                text,
                attachment_count: attachments.len(),
            }),
            _ => None,
        })
    }

    /// Returns how many assistant rows currently hold parsed Markdown blocks.
    #[cfg(any(test, feature = "automation"))]
    pub(super) fn parsed_markdown_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| row.has_parsed_markdown())
            .count()
    }

    /// Finds the virtual list item index owning `target_id` (for targeted `remeasure_items`).
    pub(super) fn find_item_index_for_id(&self, target_id: &str) -> Option<usize> {
        self.items
            .iter()
            .position(|item| item.contains_expandable_id(target_id, &self.rows))
    }

    /// Maps a viewport top virtual item index to the active TOC entry index in O(log turns).
    pub(super) fn active_toc_index(&self, top_item_index: usize) -> Option<usize> {
        if self.toc.is_empty() {
            return None;
        }
        let next_after = self
            .toc
            .partition_point(|entry| entry.item_index <= top_item_index);
        Some(next_after.saturating_sub(1))
    }

    /// Loaded prompts that start above virtual item `top_item_index`: the whole turns still above
    /// the reader. Zero inside an oversized turn whose prompt hasn't loaded yet.
    pub(super) fn turns_above(&self, top_item_index: usize) -> usize {
        self.toc
            .partition_point(|entry| entry.item_index < top_item_index)
    }

    /// Conservative vertical height estimate (in px) of virtual items above `top_item_index`,
    /// stopping once `limit_px` is exceeded. Synthetic `LoadEarlier` rows contribute zero so
    /// the pagination control never counts as readable runway.
    pub(super) fn estimated_height_above(&self, top_item_index: usize, limit_px: f32) -> f32 {
        let mut height = 0.0f32;
        let end = top_item_index.min(self.items.len());
        for item in &self.items[..end] {
            height += self.estimated_item_height(item);
            if height > limit_px {
                return height;
            }
        }
        height
    }

    fn estimated_item_height(&self, item: &VirtualItem) -> f32 {
        match item {
            VirtualItem::LoadEarlier { .. } | VirtualItem::Approval { .. } => 0.0,
            VirtualItem::User { row_idx, .. } => match &self.rows[*row_idx].entry {
                TimelineEntry::User { text, .. } => 40.0 + approx_text_lines(text, 72) * 20.0,
                _ => 60.0,
            },
            VirtualItem::Assistant { row_idx, .. } => match &self.rows[*row_idx].entry {
                TimelineEntry::Assistant { markdown, .. } => {
                    28.0 + approx_text_lines(markdown, 80) * 20.0
                }
                _ => 48.0,
            },
            VirtualItem::WorkGroup { .. } => 32.0,
            VirtualItem::LiveTail { .. } => 85.0,
            VirtualItem::EndSpacer => 120.0,
            VirtualItem::BriefProposal { .. } => 360.0,
            VirtualItem::Card { .. }
            | VirtualItem::Notice { .. }
            | VirtualItem::ChangedFiles { .. }
            | VirtualItem::WorktreeSetup { .. } => 48.0,
        }
    }

    pub(super) fn prompt_at(&self, index: usize) -> Option<&str> {
        let VirtualItem::User { row_idx, .. } = self.items.get(index)? else {
            return None;
        };
        Some(self.rows[*row_idx].entry.id())
    }

    pub(super) fn active_outline_index(
        &self,
        top: usize,
        outline: &ThreadOutline,
    ) -> Option<usize> {
        let end = self
            .prompt_positions
            .partition_point(|position| *position <= top);
        // The body cache omits work rows that can separate two canonical prompt groups.
        self.prompt_positions[..end]
            .iter()
            .rev()
            .find_map(|position| outline.by_id.get(self.prompt_at(*position)?).copied())
    }

    /// Builds lightweight [`super::viewport::RowStamp`]s representing the desired projection for
    /// frame-boundary reconciliation in [`super::viewport::TimelineViewport`].
    pub(super) fn build_row_stamps(
        &self,
        expanded_ids: &std::collections::HashSet<String>,
    ) -> Vec<super::viewport::RowStamp> {
        self.items
            .iter()
            .enumerate()
            .map(|(ix, item)| {
                let identity = self.item_identities[ix].clone();
                let mut layout_key = self.item_keys[ix].clone();
                let anchor_entry_id = item
                    .rows()
                    .and_then(|r| self.rows.get(r.start))
                    .map(|r| r.entry.id().to_owned());
                let mut entry_ids: Vec<String> = item
                    .rows()
                    .map(|r| {
                        self.rows[r]
                            .iter()
                            .map(|row| row.entry.id().to_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                match item {
                    VirtualItem::WorkGroup { id, .. } => {
                        let expanded = expanded_ids.contains(id.as_str());
                        layout_key.push_str(if expanded { ":exp1" } else { ":exp0" });
                        entry_ids.push(id.clone());
                    }
                    VirtualItem::LiveTail {
                        id: Some(id),
                        row_start,
                        row_end,
                        ..
                    } => {
                        if expanded_ids.contains(id.as_str()) {
                            let last_id = self
                                .rows
                                .get(row_end.saturating_sub(1))
                                .map_or("", |r| r.entry.id());
                            layout_key.push_str(&format!(
                                ":exp1:{}:{last_id}",
                                row_end.saturating_sub(*row_start)
                            ));
                        } else {
                            layout_key.push_str(":exp0");
                        }
                        entry_ids.push(id.clone());
                    }
                    VirtualItem::ChangedFiles { run_id, .. } => {
                        entry_ids.push(format!("changed-files:{run_id}"));
                    }
                    _ => {}
                }
                super::viewport::RowStamp {
                    identity,
                    layout_key,
                    anchor_entry_id,
                    entry_ids,
                    is_end_spacer: matches!(item, VirtualItem::EndSpacer),
                }
            })
            .collect()
    }

    /// Clears all cached rows, virtual items, and TOC entries.
    pub(super) fn clear(&mut self) {
        self.rows.clear();
        self.items.clear();
        self.prompt_positions.clear();
        self.item_keys.clear();
        self.item_identities.clear();
        self.toc.clear();
    }

    /// Synchronizes the cache against `entries`, `entry_timings`, `turn_checkpoints`,
    /// `working`, and bounded-history pagination flags, rebuilding [`Self::items`] and
    /// [`Self::toc`] without eagerly parsing Markdown.
    pub(super) fn sync(
        &mut self,
        entries: &[TimelineEntry],
        entry_timings: &HashMap<String, EntryTiming>,
        turn_checkpoints: &HashMap<String, TurnCheckpointSummary>,
        working: bool,
        has_more_history: bool,
        loading_earlier: bool,
    ) -> SyncStats {
        let mut previous: HashMap<String, CachedRow> = self
            .rows
            .drain(..)
            .map(|row| (row.entry.id().to_owned(), row))
            .collect();
        let old_keys = std::mem::take(&mut self.item_keys);
        let old_identities = std::mem::take(&mut self.item_identities);

        let mut reused = 0usize;
        let mut invalidated = 0usize;

        self.rows.reserve(entries.len());
        for entry in entries {
            // An unchanged row (the common case on every streaming update) keeps its entry and
            // parsed Markdown as they are: comparing is far cheaper than cloning the bodies.
            let prev = match previous.remove(entry.id()) {
                Some(old) if old.entry == *entry => {
                    reused += 1;
                    self.rows.push(old);
                    continue;
                }
                other => other,
            };
            let blocks = match entry {
                TimelineEntry::Assistant { markdown, .. } => {
                    let unchanged = prev.as_ref().is_some_and(|old| match &old.entry {
                        TimelineEntry::Assistant {
                            markdown: old_md, ..
                        } => old_md == markdown,
                        _ => false,
                    });
                    if unchanged {
                        reused += 1;
                        prev.and_then(|old| old.blocks.into_inner())
                    } else {
                        invalidated += 1;
                        None
                    }
                }
                _ => {
                    if prev.is_some() {
                        reused += 1;
                    }
                    None
                }
            };
            self.rows.push(CachedRow::new(entry.clone(), blocks));
        }

        self.rebuild_virtual_items(
            entry_timings,
            turn_checkpoints,
            working,
            has_more_history,
            loading_earlier,
        );

        self.splice_stats(
            &old_keys,
            &old_identities,
            entries.len(),
            reused,
            invalidated,
        )
    }

    /// Re-derives the list items from the cached rows, when only what surrounds the rows changed
    /// (the worktree setup card).
    pub(super) fn resync(
        &mut self,
        entry_timings: &HashMap<String, EntryTiming>,
        turn_checkpoints: &HashMap<String, TurnCheckpointSummary>,
        working: bool,
        has_more_history: bool,
        loading_earlier: bool,
    ) -> SyncStats {
        let old_keys = std::mem::take(&mut self.item_keys);
        let old_identities = std::mem::take(&mut self.item_identities);
        self.rebuild_virtual_items(
            entry_timings,
            turn_checkpoints,
            working,
            has_more_history,
            loading_earlier,
        );
        let total = self.rows.len();
        self.splice_stats(&old_keys, &old_identities, total, total, 0)
    }

    /// Sets which tool rows show a brief proposal card, by entry id, with each card's fingerprint.
    /// True when it changed; the next [`Self::sync`] or [`Self::resync`] applies it.
    pub(super) fn set_brief_proposals(&mut self, proposals: HashMap<String, u64>) -> bool {
        let changed = self.brief_proposals != proposals;
        self.brief_proposals = proposals;
        changed
    }

    /// Sets what the worktree setup card shows (`None`: no card). True when it changed.
    pub(super) fn set_worktree_setup(&mut self, fingerprint: Option<u64>) -> bool {
        let changed = self.worktree_setup != fingerprint;
        self.worktree_setup = fingerprint;
        changed
    }

    /// The part of the list that changed between `old_keys` and the items now.
    fn splice_stats(
        &self,
        old_keys: &[String],
        old_identities: &[String],
        total: usize,
        reused: usize,
        invalidated: usize,
    ) -> SyncStats {
        let old_item_count = old_keys.len();
        let new_item_count = self.items.len();
        let splice_start = old_keys
            .iter()
            .zip(self.item_keys.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let common_suffix = old_keys[splice_start..]
            .iter()
            .rev()
            .zip(self.item_keys[splice_start..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let splice_old_end = old_item_count - common_suffix;
        let splice_new_end = new_item_count - common_suffix;
        let old_span = splice_old_end - splice_start;
        let new_span = splice_new_end - splice_start;
        let (remeasure_prefix, remeasure_suffix) = if old_span == new_span {
            (old_span, 0)
        } else {
            let max_prefix = old_span.min(new_span);
            let prefix = old_identities[splice_start..splice_start + max_prefix]
                .iter()
                .zip(self.item_identities[splice_start..splice_start + max_prefix].iter())
                .take_while(|(a, b)| a == b)
                .count();
            let max_suffix = (old_span - prefix).min(new_span - prefix);
            let suffix = old_identities[splice_old_end - max_suffix..splice_old_end]
                .iter()
                .rev()
                .zip(
                    self.item_identities[splice_new_end - max_suffix..splice_new_end]
                        .iter()
                        .rev(),
                )
                .take_while(|(a, b)| a == b)
                .count();
            (prefix, suffix)
        };
        let at_head = splice_start == 0
            || (splice_start == 1
                && matches!(self.items.first(), Some(VirtualItem::LoadEarlier { .. })));
        let prepended_delta = if at_head && common_suffix > 0 {
            isize::try_from(splice_new_end).unwrap_or(isize::MAX)
                - isize::try_from(splice_old_end).unwrap_or(isize::MAX)
        } else {
            0
        };

        SyncStats {
            total,
            reused,
            invalidated,
            splice_start,
            splice_old_end,
            splice_new_end,
            remeasure_prefix,
            remeasure_suffix,
            prepended_delta,
            old_item_count,
            new_item_count,
        }
    }

    fn rebuild_virtual_items(
        &mut self,
        entry_timings: &HashMap<String, EntryTiming>,
        turn_checkpoints: &HashMap<String, TurnCheckpointSummary>,
        working: bool,
        has_more_history: bool,
        loading_earlier: bool,
    ) {
        let rows = &self.rows;
        let proposals = &self.brief_proposals;
        let proposal_of = |entry: &TimelineEntry| match entry {
            TimelineEntry::Tool { id, .. } => proposals.get(id).copied(),
            _ => None,
        };
        // Terminal assistant message per run, and the live turn's start (after the last user
        // prompt) while working, for `show_meta`.
        let mut last_assistant_by_run: HashMap<&str, usize> = HashMap::new();
        for (i, row) in rows.iter().enumerate() {
            if let TimelineEntry::Assistant {
                run_id: Some(run), ..
            } = &row.entry
            {
                last_assistant_by_run.insert(run.as_str(), i);
            }
        }
        let live_turn_start = if working {
            rows.iter()
                .rposition(|r| matches!(r.entry, TimelineEntry::User { .. }))
                .map_or(0, |i| i + 1)
        } else {
            usize::MAX
        };
        let mut base_items: Vec<VirtualItem> = Vec::with_capacity(rows.len());
        let mut idx = 0usize;

        while idx < rows.len() {
            // A brief proposal stands alone in the timeline, between the work around it.
            if let Some(fingerprint) = proposal_of(&rows[idx].entry) {
                base_items.push(VirtualItem::BriefProposal {
                    row_idx: idx,
                    fingerprint,
                });
                idx += 1;
                continue;
            }
            match &rows[idx].entry {
                TimelineEntry::Thinking { .. } | TimelineEntry::Tool { .. } => {
                    let start = idx;
                    while idx < rows.len()
                        && is_work_entry(&rows[idx].entry)
                        && proposal_of(&rows[idx].entry).is_none()
                    {
                        idx += 1;
                    }
                    // Work right after a steer message folds under its own `Continued` row.
                    let continues_steer = start > 0
                        && matches!(
                            rows[start - 1].entry,
                            TimelineEntry::User { is_steer: true, .. }
                        );
                    base_items.push(VirtualItem::WorkGroup {
                        id: format!("work-group-{}", rows[start].entry.id()),
                        row_start: start,
                        row_end: idx,
                        continues_steer,
                    });
                }
                TimelineEntry::User {
                    created_by_agent, ..
                } => {
                    let is_human_user = |entry: &TimelineEntry| {
                        matches!(
                            entry,
                            TimelineEntry::User {
                                created_by_agent: false,
                                ..
                            }
                        )
                    };
                    let grouped_with_previous =
                        !*created_by_agent && idx > 0 && is_human_user(&rows[idx - 1].entry);
                    let grouped_with_next = !*created_by_agent
                        && idx + 1 < rows.len()
                        && is_human_user(&rows[idx + 1].entry);
                    base_items.push(VirtualItem::User {
                        row_idx: idx,
                        grouped_with_previous,
                        grouped_with_next,
                    });
                    idx += 1;
                }
                // Queued messages draw in the tray above the composer, not in the timeline.
                TimelineEntry::QueuedUser { .. } => {
                    idx += 1;
                }
                TimelineEntry::Assistant {
                    run_id, streaming, ..
                } => {
                    let terminal = match run_id {
                        Some(run) => last_assistant_by_run.get(run.as_str()) == Some(&idx),
                        None => !rows[idx + 1..]
                            .iter()
                            .take_while(|r| !matches!(r.entry, TimelineEntry::User { .. }))
                            .any(|r| matches!(r.entry, TimelineEntry::Assistant { .. })),
                    };
                    let show_meta = terminal && !*streaming && idx < live_turn_start;
                    let followed_by_work = idx + 1 < rows.len()
                        && matches!(
                            rows[idx + 1].entry,
                            TimelineEntry::Thinking { .. }
                                | TimelineEntry::Tool { .. }
                                | TimelineEntry::Approval { .. }
                                | TimelineEntry::UserInputRequest { .. }
                                | TimelineEntry::SecretRequest { .. }
                                | TimelineEntry::OrbitTask { .. }
                                | TimelineEntry::Subagent { .. }
                        );
                    // Reserve the 28px meta slot on the terminal live assistant row so completing
                    // the turn never inserts height; interim assistant blocks followed by work
                    // never reserve a stray 28px gap.
                    let reserve_meta = terminal && !show_meta && !followed_by_work;
                    base_items.push(VirtualItem::Assistant {
                        row_idx: idx,
                        followed_by_work,
                        show_meta,
                        reserve_meta,
                    });
                    idx += 1;
                }
                TimelineEntry::Approval { .. } => {
                    base_items.push(VirtualItem::Approval { row_idx: idx });
                    idx += 1;
                }
                TimelineEntry::UserInputRequest { .. }
                | TimelineEntry::SecretRequest { .. }
                | TimelineEntry::EmbeddedDocument { .. }
                | TimelineEntry::OrbitTask { .. }
                | TimelineEntry::ProposedPlan { .. }
                | TimelineEntry::Subagent { .. }
                | TimelineEntry::BackgroundCommand { .. }
                | TimelineEntry::BackgroundWork { .. }
                | TimelineEntry::McpSignIn { .. } => {
                    base_items.push(VirtualItem::Card { row_idx: idx });
                    idx += 1;
                }
                TimelineEntry::Notice { .. } => {
                    base_items.push(VirtualItem::Notice { row_idx: idx });
                    idx += 1;
                }
            }
        }

        let item_run_id = |item: &VirtualItem| -> Option<&str> {
            let id = rows[item.rows()?.next_back()?].entry.id();
            entry_timings.get(id).and_then(|t| t.run_id.as_deref())
        };

        // Only a trailing WorkGroup in an actively working turn becomes a unified `LiveTail`
        // (rendering `"Working for …"` + compact thought/activity rows in one item). Every
        // earlier WorkGroup — including one followed by an Assistant reply, User message, or card
        // — stays a settled `"Worked for …"` fold.
        let trailing_live_group =
            working && matches!(base_items.last(), Some(VirtualItem::WorkGroup { .. }));
        if trailing_live_group
            && let Some(VirtualItem::WorkGroup {
                id,
                row_start,
                row_end,
                continues_steer,
            }) = base_items.pop()
        {
            base_items.push(VirtualItem::LiveTail {
                id: Some(id),
                row_start,
                row_end,
                active_tool_row: None,
                continues_steer,
            });
        }

        // If an earlier tool in the active turn is still `Running` after an assistant reply or
        // card (e.g. a background `schedule` timer), surface it under the trailing `"Working for …"`
        // indicator below the last message.
        let active_turn_running_tool: Option<usize> = if working && !trailing_live_group {
            let start = live_turn_start.min(rows.len());
            rows[start..]
                .iter()
                .enumerate()
                .rev()
                .find_map(|(offset, row)| match &row.entry {
                    TimelineEntry::Tool {
                        status: ItemStatus::Running,
                        ..
                    } => Some(start + offset),
                    _ => None,
                })
        } else {
            None
        };

        let mut items: Vec<VirtualItem> = Vec::with_capacity(base_items.len() + 9);
        let mut toc: Vec<TocEntry> = Vec::new();

        if has_more_history {
            items.push(VirtualItem::LoadEarlier {
                loading: loading_earlier,
            });
        }

        // The worktree setup card follows the first user message (web `MessagesTimeline.logic`).
        let mut worktree_placed = false;
        for (base_idx, item) in base_items.iter().enumerate() {
            let out_idx = items.len();
            match item {
                VirtualItem::User {
                    row_idx,
                    grouped_with_previous,
                    ..
                } => {
                    if !*grouped_with_previous
                        && let TimelineEntry::User {
                            id,
                            text,
                            created_by_agent,
                            ..
                        } = &rows[*row_idx].entry
                    {
                        toc.push(TocEntry {
                            turn_number: toc.len() + 1,
                            item_index: out_idx,
                            entry_id: id.clone(),
                            preview: single_line_preview(&humanize_task_ids(rows, text)),
                            assistant_preview: None,
                            is_agent_prompt: *created_by_agent,
                            has_checkpoint: false,
                            has_error: false,
                        });
                    }
                }
                VirtualItem::Assistant { row_idx, .. } => {
                    if let TimelineEntry::Assistant { markdown, .. } = &rows[*row_idx].entry
                        && let Some(last) = toc.last_mut()
                    {
                        let excerpt = assistant_excerpt(markdown);
                        if !excerpt.is_empty() {
                            last.assistant_preview = Some(excerpt);
                        }
                    }
                }
                VirtualItem::WorkGroup {
                    row_start, row_end, ..
                }
                | VirtualItem::LiveTail {
                    row_start, row_end, ..
                } if *row_start < *row_end => {
                    let has_failed_tool = rows[*row_start..*row_end].iter().any(|r| {
                        matches!(
                            r.entry,
                            TimelineEntry::Tool {
                                status: ItemStatus::Failed,
                                ..
                            }
                        )
                    });
                    if has_failed_tool && let Some(last) = toc.last_mut() {
                        last.has_error = true;
                    }
                }
                VirtualItem::Notice { row_idx } => {
                    if matches!(
                        rows[*row_idx].entry,
                        TimelineEntry::Notice {
                            level: conn_state::NoticeLevel::Error,
                            ..
                        }
                    ) && let Some(last) = toc.last_mut()
                    {
                        last.has_error = true;
                    }
                }
                VirtualItem::Card { row_idx } => {
                    if matches!(
                        rows[*row_idx].entry,
                        TimelineEntry::Subagent {
                            status: conn_state::TurnItemStatus::Failed,
                            ..
                        }
                    ) && let Some(last) = toc.last_mut()
                    {
                        last.has_error = true;
                    }
                }
                _ => {}
            }

            items.push(item.clone());
            if let Some(fingerprint) = self.worktree_setup
                && !worktree_placed
                && matches!(item, VirtualItem::User { .. })
            {
                items.push(VirtualItem::WorktreeSetup { fingerprint });
                worktree_placed = true;
            }

            // Insert ChangedFiles card after the final non-user item belonging to a run.
            if !matches!(item, VirtualItem::User { .. })
                && let Some(run_id) = item_run_id(item)
            {
                let next_same_run = base_items
                    .get(base_idx + 1)
                    .and_then(item_run_id)
                    .is_some_and(|next_id| next_id == run_id);
                if !next_same_run
                    && let Some(cp) = turn_checkpoints.get(run_id).filter(|c| c.file_count > 0)
                {
                    if let Some(last) = toc.last_mut() {
                        last.has_checkpoint = true;
                    }
                    items.push(VirtualItem::ChangedFiles {
                        run_id: run_id.to_owned(),
                        summary: cp.clone(),
                    });
                }
            }
        }

        // Hide the trailing `LiveTail` once prose is streaming at the tail, unless an earlier tool
        // in the active turn is still `Running` (e.g. a waiting `schedule` timer), in which case
        // surface that tool under `"Working for …"` below the message.
        let trailing_assistant = matches!(base_items.last(), Some(VirtualItem::Assistant { .. }));
        if working
            && !trailing_live_group
            && (!trailing_assistant || active_turn_running_tool.is_some())
        {
            items.push(VirtualItem::LiveTail {
                id: None,
                row_start: 0,
                row_end: 0,
                active_tool_row: active_turn_running_tool,
                continues_steer: false,
            });
        }
        if let Some(fingerprint) = self.worktree_setup
            && !worktree_placed
        {
            items.push(VirtualItem::WorktreeSetup { fingerprint });
        }
        if !items.is_empty() {
            items.push(VirtualItem::EndSpacer);
        }

        // A block's space below depends on the block after it (see `timeline_spacing`), so its
        // key changes with that block's lead, and the list measures it again.
        let item_keys = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                // The theme's insets do not change the key: a theme change measures every row.
                let next = super::timeline_spacing::next_lead(&items, index, rows, false);
                format!("{}:{next:?}", item.stable_key(rows))
            })
            .collect();
        let item_identities = items.iter().map(|item| item.identity_key(rows)).collect();
        self.prompt_positions.clear();
        self.prompt_positions.extend(
            items.iter().enumerate().filter_map(|(index, item)| {
                matches!(item, VirtualItem::User { .. }).then_some(index)
            }),
        );
        self.items = items;
        self.item_keys = item_keys;
        self.item_identities = item_identities;
        self.toc = toc;
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_timings() -> HashMap<String, EntryTiming> {
        HashMap::new()
    }

    fn empty_checkpoints() -> HashMap<String, TurnCheckpointSummary> {
        HashMap::new()
    }

    /// Main-thread cost of opening a large thread, at the dev profile's opt-level.
    ///
    /// `cargo test -p conn-app --bin conn-app -- --ignored --nocapture bench_row_cache_sync`
    #[test]
    #[ignore = "latency benchmark; run explicitly"]
    fn bench_row_cache_sync() {
        use conn_state::{ThreadState, ThreadStreamItem};
        use conn_state_testkit::{SyntheticThread, synthetic_thread_snapshot_json};
        use std::time::Instant;
        for mib in [1usize, 5, 20] {
            let raw = synthetic_thread_snapshot_json(SyntheticThread::sized(mib * 1024 * 1024));
            let Ok(item) = serde_json::from_str::<ThreadStreamItem>(&raw) else {
                panic!("synthetic snapshot must decode");
            };
            let mut thread = ThreadState::new("bench");
            thread.apply(item);
            let mut cache = RowCache::default();
            let t = Instant::now();
            let first = cache.sync(
                &thread.entries,
                &thread.entry_timings,
                &thread.turn_checkpoints,
                false,
                false,
                false,
            );
            let first_ms = t.elapsed().as_secs_f64() * 1e3;
            let t = Instant::now();
            let again = cache.sync(
                &thread.entries,
                &thread.entry_timings,
                &thread.turn_checkpoints,
                false,
                false,
                false,
            );
            let again_ms = t.elapsed().as_secs_f64() * 1e3;
            let t = Instant::now();
            let timings = thread.entry_timings.clone();
            let clone_ms = t.elapsed().as_secs_f64() * 1e3;
            drop(timings);
            println!(
                "{} entries / {} items: first sync {first_ms:.1} ms, unchanged re-sync {again_ms:.1} ms (reused {}), entry_timings clone {clone_ms:.1} ms",
                first.total, first.new_item_count, again.reused
            );
        }
    }

    #[test]
    fn lazily_parses_markdown_and_reuses_unchanged_rows_across_streaming() {
        let mut cache = RowCache::default();
        let initial = vec![
            TimelineEntry::User {
                id: "u1".to_owned(),
                text: "Hello".to_owned(),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                review_comments: Vec::new(),
                is_steer: false,
                run_id: None,
            },
            TimelineEntry::Assistant {
                id: "a1".to_owned(),
                markdown: "First reply".to_owned(),
                streaming: false,
                created_at: None,
                run_id: None,
                status: ItemStatus::Completed,
            },
            TimelineEntry::Assistant {
                id: "a2".to_owned(),
                markdown: "Streaming...".to_owned(),
                streaming: true,
                created_at: None,
                run_id: None,
                status: ItemStatus::Completed,
            },
        ];

        let s1 = cache.sync(
            &initial,
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        assert_eq!(s1.total, 3, "initial sync count");
        assert_eq!(
            cache.parsed_markdown_count(),
            0,
            "sync must NOT eagerly parse markdown for offscreen rows"
        );

        // Simulate rendering only `a1` (as if visible in viewport).
        let a1_blocks = cache.rows()[1].markdown_blocks();
        let a1_ptr = a1_blocks.as_ptr();
        assert_eq!(cache.parsed_markdown_count(), 1, "only rendered row parsed");

        // Stream a delta into `a2`; `a1` must keep the exact same Arc allocation,
        // and `splice_start` must preserve the unchanged prefix (`u1`, `a1`).
        let mut updated = initial.clone();
        updated[2] = TimelineEntry::Assistant {
            id: "a2".to_owned(),
            markdown: "Streaming... more text".to_owned(),
            streaming: true,
            created_at: None,
            run_id: None,
            status: ItemStatus::Completed,
        };
        let s2 = cache.sync(
            &updated,
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        assert_eq!(s2.reused, 2, "user + unchanged assistant reused");
        assert_eq!(s2.invalidated, 1, "only changed assistant invalidated");
        assert_eq!(
            s2.splice_start, 2,
            "prefix u1 + a1 preserved for ListState::splice"
        );
        let a1_ptr_after = cache.rows()[1].markdown_blocks().as_ptr();
        assert_eq!(
            a1_ptr, a1_ptr_after,
            "unchanged assistant row must reuse Arc<[MarkdownBlock]>"
        );

        // Finishing streaming without changing markdown must also reuse parsed blocks.
        let _ = cache.rows()[2].markdown_blocks();
        assert_eq!(cache.parsed_markdown_count(), 2);
        updated[2] = TimelineEntry::Assistant {
            id: "a2".to_owned(),
            markdown: "Streaming... more text".to_owned(),
            streaming: false,
            created_at: None,
            run_id: None,
            status: ItemStatus::Completed,
        };
        let s3 = cache.sync(
            &updated,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            false,
            false,
        );
        assert_eq!(s3.invalidated, 0, "same markdown must not invalidate");
        assert_eq!(cache.parsed_markdown_count(), 2, "both parsed arcs kept");
    }

    #[test]
    fn builds_toc_outline_and_binary_searches_active_turn() {
        let mut cache = RowCache::default();
        let mut entries = Vec::new();
        let mut timings = HashMap::new();
        let mut checkpoints = HashMap::new();

        for turn in 1..=5 {
            entries.push(TimelineEntry::User {
                id: format!("u{turn}"),
                text: format!("Turn {turn} prompt\nsecond line"),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                review_comments: Vec::new(),
                is_steer: false,
                run_id: None,
            });
            entries.push(TimelineEntry::Tool {
                id: format!("t{turn}"),
                kind: "command".to_owned(),
                title: "cargo test".to_owned(),
                detail: None,
                status: if turn == 3 {
                    ItemStatus::Failed
                } else {
                    ItemStatus::Completed
                },
                output_omitted: false,
            });
            let aid = format!("a{turn}");
            entries.push(TimelineEntry::Assistant {
                id: aid.clone(),
                markdown: format!("Reply {turn}"),
                streaming: false,
                created_at: None,
                run_id: None,
                status: ItemStatus::Completed,
            });
            timings.insert(
                aid,
                EntryTiming {
                    run_id: Some(format!("r{turn}")),
                    started_at_ms: None,
                    completed_at_ms: None,
                },
            );
            if turn == 2 {
                checkpoints.insert(
                    format!("r{turn}"),
                    TurnCheckpointSummary {
                        run_id: format!("r{turn}"),
                        app_run_ordinal: Some(turn as i64),
                        file_count: 3,
                        additions: 42,
                        deletions: 7,
                        files: Vec::new(),
                    },
                );
            }
        }

        cache.sync(&entries, &timings, &checkpoints, false, false, false);
        assert_eq!(cache.toc().len(), 5, "one TOC entry per user turn");
        assert_eq!(cache.toc()[0].preview, "Turn 1 prompt");
        assert!(cache.toc()[1].has_checkpoint, "turn 2 flagged checkpoint");
        assert!(cache.toc()[2].has_error, "turn 3 flagged failed tool");

        // Virtual items for turn 1: [0]=u1, [1]=wg1, [2]=a1; turn 2 starts at [3]=u2.
        assert_eq!(cache.toc()[0].item_index, 0);
        assert_eq!(cache.toc()[1].item_index, 3);
        // Turn 2 has a ChangedFiles card at [6], so turn 3 starts at [7].
        assert_eq!(cache.toc()[2].item_index, 7);

        assert_eq!(cache.active_toc_index(0), Some(0));
        assert_eq!(cache.active_toc_index(2), Some(0));
        assert_eq!(cache.active_toc_index(3), Some(1));
        assert_eq!(cache.active_toc_index(6), Some(1));
        assert_eq!(cache.active_toc_index(7), Some(2));
        assert_eq!(cache.active_toc_index(999), Some(4));

        // Whole turns above the reader, which decide when the next older page is fetched.
        assert_eq!(cache.turns_above(0), 0, "at the first prompt");
        assert_eq!(cache.turns_above(2), 1, "inside turn 1");
        assert_eq!(cache.turns_above(3), 1, "at turn 2's prompt");
        assert_eq!(cache.turns_above(7), 2);
        assert_eq!(cache.turns_above(999), 5);
    }

    #[test]
    fn groups_consecutive_work_entries_and_flags_neighbors() {
        let mut cache = RowCache::default();
        let entries = vec![
            TimelineEntry::User {
                id: "u1".to_owned(),
                text: "First".to_owned(),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                review_comments: Vec::new(),
                is_steer: false,
                run_id: None,
            },
            TimelineEntry::User {
                id: "u2".to_owned(),
                text: "Second".to_owned(),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                review_comments: Vec::new(),
                is_steer: false,
                run_id: None,
            },
            TimelineEntry::Thinking {
                id: "th1".to_owned(),
                text: "Plan".to_owned(),
                streaming: false,
            },
            TimelineEntry::Tool {
                id: "t1".to_owned(),
                kind: "command".to_owned(),
                title: "cargo test".to_owned(),
                detail: None,
                status: ItemStatus::Completed,
                output_omitted: false,
            },
            TimelineEntry::Approval {
                id: "ap1".to_owned(),
                title: "Run rm".to_owned(),
                detail: None,
            },
            TimelineEntry::Tool {
                id: "t2".to_owned(),
                kind: "file_change".to_owned(),
                title: "Edited main.rs".to_owned(),
                detail: None,
                status: ItemStatus::Running,
                output_omitted: false,
            },
            TimelineEntry::Assistant {
                id: "a1".to_owned(),
                markdown: "All done.".to_owned(),
                streaming: false,
                created_at: None,
                run_id: None,
                status: ItemStatus::Completed,
            },
        ];
        cache.sync(
            &entries,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            false,
            false,
        );
        let items = cache.items();
        assert_eq!(
            items.len(),
            7,
            "expected 2 users, 2 work groups, 1 approval, 1 assistant, and 1 EndSpacer"
        );
        assert_eq!(
            cache.toc().len(),
            1,
            "consecutive human user bubbles fold into one TOC turn"
        );
        assert!(matches!(
            items[0],
            VirtualItem::User {
                grouped_with_previous: false,
                grouped_with_next: true,
                ..
            }
        ));
        assert!(matches!(
            items[1],
            VirtualItem::User {
                grouped_with_previous: true,
                grouped_with_next: false,
                ..
            }
        ));
        assert!(matches!(
            &items[2],
            VirtualItem::WorkGroup {
                id,
                row_start: 2,
                row_end: 4,
                continues_steer: false,
            } if id == "work-group-th1"
        ));
        assert!(matches!(items[3], VirtualItem::Approval { row_idx: 4 }));
        // Non-trailing WorkGroup before a completed Assistant settles even if a tool entry
        // inside it still carries `ItemStatus::Running`.
        assert!(matches!(
            &items[4],
            VirtualItem::WorkGroup {
                id,
                row_start: 5,
                row_end: 6,
                continues_steer: false,
            } if id == "work-group-t2"
        ));
        assert!(matches!(
            items[5],
            VirtualItem::Assistant {
                row_idx: 6,
                followed_by_work: false,
                show_meta: true,
                reserve_meta: false,
            }
        ));
    }

    #[test]
    fn load_earlier_row_shifts_toc_and_tracks_prepend_delta_for_scroll_anchoring() {
        let mut cache = RowCache::default();
        let initial = vec![
            TimelineEntry::User {
                id: "u3".to_owned(),
                text: "Latest prompt".to_owned(),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                review_comments: Vec::new(),
                is_steer: false,
                run_id: None,
            },
            TimelineEntry::Assistant {
                id: "a3".to_owned(),
                markdown: "Latest reply".to_owned(),
                streaming: false,
                created_at: None,
                run_id: None,
                status: ItemStatus::Completed,
            },
        ];

        // 1. Bounded snapshot with has_more_history=true prepends LoadEarlier at index 0.
        let s1 = cache.sync(
            &initial,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            true,
            false,
        );
        assert_eq!(s1.new_item_count, 4);
        assert_eq!(
            cache.items()[0],
            VirtualItem::LoadEarlier { loading: false }
        );
        assert_eq!(
            cache.toc()[0].item_index,
            1,
            "TOC turn 1 must account for LoadEarlier row at index 0"
        );

        // 2. Switching loading_earlier to true splices only index 0 with zero prepend delta.
        let s2 = cache.sync(
            &initial,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            true,
            true,
        );
        assert_eq!(s2.splice_start, 0);
        assert_eq!(s2.splice_old_end, 1);
        assert_eq!(s2.splice_new_end, 1);
        assert_eq!(s2.prepended_delta, 0);
        assert_eq!(cache.items()[0], VirtualItem::LoadEarlier { loading: true });

        // 3. Prepending 2 older entries while keeping has_more_history=true yields +2 delta.
        let with_page_2 = vec![
            TimelineEntry::User {
                id: "u2".to_owned(),
                text: "Middle prompt".to_owned(),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                review_comments: Vec::new(),
                is_steer: false,
                run_id: None,
            },
            TimelineEntry::Assistant {
                id: "a2".to_owned(),
                markdown: "Middle reply".to_owned(),
                streaming: false,
                created_at: None,
                run_id: None,
                status: ItemStatus::Completed,
            },
            initial[0].clone(),
            initial[1].clone(),
        ];
        let s3 = cache.sync(
            &with_page_2,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            true,
            false,
        );
        assert_eq!(s3.splice_start, 0);
        assert_eq!(s3.splice_old_end, 1);
        assert_eq!(s3.splice_new_end, 3);
        assert_eq!(s3.prepended_delta, 2);
        assert_eq!(cache.items().len(), 6);

        // 4. Prepending final 2 entries with has_more_history=false removes LoadEarlier (+1 net delta).
        let with_page_1 = vec![
            TimelineEntry::User {
                id: "u1".to_owned(),
                text: "First prompt".to_owned(),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                review_comments: Vec::new(),
                is_steer: false,
                run_id: None,
            },
            TimelineEntry::Assistant {
                id: "a1".to_owned(),
                markdown: "First reply".to_owned(),
                streaming: false,
                created_at: None,
                run_id: None,
                status: ItemStatus::Completed,
            },
            with_page_2[0].clone(),
            with_page_2[1].clone(),
            with_page_2[2].clone(),
            with_page_2[3].clone(),
        ];
        let s4 = cache.sync(
            &with_page_1,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            false,
            false,
        );
        assert_eq!(s4.splice_start, 0);
        assert_eq!(s4.splice_old_end, 1);
        assert_eq!(s4.splice_new_end, 2);
        assert_eq!(s4.prepended_delta, 1);
        assert_eq!(cache.items().len(), 7);
        assert_eq!(cache.toc()[0].item_index, 0);

        // 5. Direct prepend with LoadEarlier staying loading=false (splice_start == 1) also shifts.
        let mut cache2 = RowCache::default();
        cache2.sync(
            &initial,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            true,
            false,
        );
        let s5 = cache2.sync(
            &with_page_2,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            true,
            false,
        );
        assert_eq!(s5.splice_start, 1);
        assert_eq!(s5.prepended_delta, 2);
    }

    #[test]
    fn queued_messages_leave_the_timeline_and_stay_in_the_cached_rows() {
        let mut cache = RowCache::default();
        let entries = vec![
            TimelineEntry::User {
                id: "u1".to_owned(),
                text: "Start".to_owned(),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                review_comments: Vec::new(),
                is_steer: false,
                run_id: None,
            },
            TimelineEntry::QueuedUser {
                id: "turn-item:q1".to_owned(),
                run_id: "run-q1".to_owned(),
                message_id: "q1".to_owned(),
                text: "ABCD".to_owned(),
                attachments: Vec::new(),
                created_at: "2026-11-22T12:00:00.000Z".to_owned(),
                created_by_agent: false,
            },
        ];

        cache.sync(
            &entries,
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        // The queue draws in the tray above the composer, so the timeline ends at `LiveTail` + `EndSpacer`.
        assert_eq!(
            cache.items().len(),
            3,
            "expected User, LiveTail, EndSpacer, and no row for the queued message"
        );
        assert!(
            matches!(cache.items()[1], VirtualItem::LiveTail { .. }),
            "the timeline has LiveTail after User"
        );
        assert!(
            matches!(cache.items()[2], VirtualItem::EndSpacer),
            "the timeline ends at EndSpacer"
        );
        assert_eq!(
            cache.toc().len(),
            1,
            "queued messages should not be counted as sent TOC turns"
        );
        // The tray reads the queued messages from the cached rows, in order.
        let queued: Vec<&str> = cache.queued_runs().map(|queued| queued.run_id).collect();
        assert_eq!(queued, vec!["run-q1"]);
    }

    #[test]
    fn delegated_task_ids_in_agent_prompts_show_the_task_title() {
        let task_id = "node:delegated-task:command:mcp:abc:delegate-task";
        let rows = vec![CachedRow::new(
            TimelineEntry::Subagent {
                id: task_id.to_owned(),
                child_thread_id: None,
                title: "Fix the minimap".to_owned(),
                role: "claudeAgent".to_owned(),
                status: conn_state::TurnItemStatus::Completed,
                summary: None,
                remote_child: None,
                created_at: None,
                started_at: None,
                completed_at: None,
            },
            None,
        )];
        let text = format!("Delegated task {task_id} reached a terminal state.");
        assert_eq!(
            humanize_task_ids(&rows, &text),
            "Delegated task \u{201c}Fix the minimap\u{201d} reached a terminal state."
        );
        assert_eq!(
            humanize_task_ids(&[], &text),
            "Delegated task reached a terminal state."
        );
    }

    #[test]
    fn a_pending_request_keeps_the_work_around_it_in_separate_groups() {
        let tool = |id: &str| TimelineEntry::Tool {
            id: id.to_owned(),
            kind: "command".to_owned(),
            title: "cargo test".to_owned(),
            detail: None,
            status: ItemStatus::Completed,
            output_omitted: false,
        };
        let entries = vec![
            tool("t1"),
            TimelineEntry::UserInputRequest {
                id: "input".to_owned(),
                request_id: "req".to_owned(),
                title: None,
                questions: Vec::new(),
                status: conn_state::TurnItemStatus::Pending,
                pending: true,
                answers: Vec::new(),
                dismissible: false,
                created_at: None,
            },
            tool("t2"),
            TimelineEntry::SecretRequest {
                id: "secret".to_owned(),
                label: "Token".to_owned(),
                reason: String::new(),
                url: None,
                placeholder: None,
                file_delivery: false,
                status: conn_state::SecretRequestStatus::Pending,
                pending: true,
                created_at: None,
            },
            tool("tool3"),
        ];
        let mut cache = RowCache::default();
        cache.sync(
            &entries,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            false,
            false,
        );
        let items = cache.items();
        assert_eq!(
            items.len(),
            6,
            "three work groups, two requests, and EndSpacer"
        );
        assert!(matches!(items[0], VirtualItem::WorkGroup { .. }));
        assert!(matches!(items[1], VirtualItem::Card { row_idx: 1 }));
        assert!(matches!(items[2], VirtualItem::WorkGroup { .. }));
        assert!(matches!(items[3], VirtualItem::Card { row_idx: 3 }));
        assert!(matches!(items[4], VirtualItem::WorkGroup { .. }));
    }

    #[test]
    fn a_brief_proposal_stands_apart_from_the_work_around_it() {
        let tool = |id: &str| TimelineEntry::Tool {
            id: id.to_owned(),
            kind: "dynamic_tool".to_owned(),
            title: "mcp__conn__propose_orbit_task_brief".to_owned(),
            detail: None,
            status: ItemStatus::Completed,
            output_omitted: false,
        };
        let entries = vec![
            tool("t1"),
            tool("proposal"),
            tool("t2"),
            tool("tool3"),
            tool("broken"),
        ];
        let mut cache = RowCache::default();
        // Only a row whose validated proposal the thread holds is split out; a malformed one
        // (`broken`) stays an ordinary tool row in its work group.
        assert!(cache.set_brief_proposals(HashMap::from([("proposal".to_owned(), 7)])));
        cache.sync(
            &entries,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            false,
            false,
        );
        let items = cache.items().to_vec();
        assert_eq!(
            items.len(),
            4,
            "work, the proposal, work, and EndSpacer: {items:?}"
        );
        assert!(matches!(
            items[0],
            VirtualItem::WorkGroup {
                row_start: 0,
                row_end: 1,
                ..
            }
        ));
        assert!(matches!(
            items[1],
            VirtualItem::BriefProposal {
                row_idx: 1,
                fingerprint: 7
            }
        ));
        assert!(matches!(
            items[2],
            VirtualItem::WorkGroup {
                row_start: 2,
                row_end: 5,
                ..
            }
        ));
        assert!(
            !cache
                .items()
                .iter()
                .any(|item| matches!(item, VirtualItem::Card { .. })),
            "a proposal is never a task card"
        );
        assert_eq!(cache.find_item_index_for_id("proposal"), Some(1));

        // A new fingerprint (an edit) changes only the proposal's key, so only it is measured
        // again.
        assert!(cache.set_brief_proposals(HashMap::from([("proposal".to_owned(), 8)])));
        let stats = cache.resync(&empty_timings(), &empty_checkpoints(), false, false, false);
        assert_eq!(
            (
                stats.splice_start,
                stats.splice_old_end,
                stats.splice_new_end
            ),
            (1, 2, 2)
        );
        assert!(!cache.set_brief_proposals(HashMap::from([("proposal".to_owned(), 8)])));
    }

    #[test]
    fn estimated_height_above_excludes_load_earlier_and_tracks_short_typical_and_partial_turns() {
        let mut cache = RowCache::default();
        let make_user = |n: usize, text: &str| TimelineEntry::User {
            id: format!("u-{n}"),
            text: text.to_owned(),
            created_by_agent: false,
            sender: None,
            created_at: None,
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some(format!("run-{n}")),
        };
        let make_assistant = |n: usize, md: &str| TimelineEntry::Assistant {
            id: format!("a-{n}"),
            markdown: md.to_owned(),
            streaming: false,
            created_at: None,
            run_id: Some(format!("run-{n}")),
            status: ItemStatus::Completed,
        };

        // Oversized partial turn (no user prompt loaded yet) with LoadEarlier at ix 0.
        let partial = vec![make_assistant(1, "Part of a long turn")];
        cache.sync(
            &partial,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            true,
            false,
        );
        assert_eq!(cache.turns_above(1), 0, "no prompt above partial turn");
        assert!(
            cache.estimated_height_above(1, 3_200.0).abs() < f32::EPSILON,
            "LoadEarlier at ix 0 must contribute 0px to readable runway"
        );

        // Short 1-line turns: 10 turns stays well under a 3200px delayed-page runway,
        // while 40 short turns exceeds the limit and short-circuits.
        let short_entries: Vec<TimelineEntry> = (0..40)
            .flat_map(|n| [make_user(n, "ok"), make_assistant(n, "done")])
            .collect();
        cache.sync(
            &short_entries,
            &empty_timings(),
            &empty_checkpoints(),
            false,
            true,
            false,
        );
        let ten_turns_top = 1 + 10 * 2;
        assert_eq!(
            cache.turns_above(ten_turns_top),
            10,
            "ten short turns above"
        );
        assert!(
            cache.estimated_height_above(ten_turns_top, 3_200.0) < 3_200.0,
            "ten short turns should still qualify for vertical-runway prefetch"
        );
        let forty_turns_top = 1 + 40 * 2;
        assert!(
            cache.estimated_height_above(forty_turns_top, 3_200.0) > 3_200.0,
            "forty short turns should exceed the prefetch runway"
        );
    }

    #[test]
    fn hides_trailing_working_during_live_assistant_and_reserves_only_terminal_meta() {
        let mut cache = RowCache::default();
        let u1 = TimelineEntry::User {
            id: "u1".into(),
            text: "Hello".into(),
            created_by_agent: false,
            sender: None,
            created_at: None,
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some("run-1".into()),
        };
        let a_streaming = TimelineEntry::Assistant {
            id: "a1".into(),
            markdown: "Streaming answer".into(),
            streaming: true,
            created_at: None,
            run_id: Some("run-1".into()),
            status: ItemStatus::Running,
        };
        let tool_live = TimelineEntry::Tool {
            id: "t1".into(),
            kind: "command".into(),
            title: "cargo check".into(),
            detail: None,
            status: ItemStatus::Running,
            output_omitted: false,
        };
        let a_final = TimelineEntry::Assistant {
            id: "a2".into(),
            markdown: "Final answer".into(),
            streaming: true,
            created_at: None,
            run_id: Some("run-1".into()),
            status: ItemStatus::Running,
        };

        // 1. Live turn with trailing Assistant: LiveTail is hidden; terminal assistant reserves meta.
        cache.sync(
            &[u1.clone(), a_streaming],
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        assert!(
            !cache
                .items()
                .iter()
                .any(|item| matches!(item, VirtualItem::LiveTail { .. })),
            "trailing LiveTail must stay hidden when Assistant is last while working"
        );
        assert!(matches!(
            cache.items(),
            [
                VirtualItem::User { .. },
                VirtualItem::Assistant {
                    show_meta: false,
                    reserve_meta: true,
                    ..
                },
                VirtualItem::EndSpacer,
            ]
        ));

        // 2. Multi-step turn: interim Assistant followed by live tool produces unified LiveTail,
        //    and interim Assistant does NOT reserve stray 28px meta height.
        let a_interim = TimelineEntry::Assistant {
            id: "a1".into(),
            markdown: "Let me check that first.".into(),
            streaming: false,
            created_at: None,
            run_id: Some("run-1".into()),
            status: ItemStatus::Completed,
        };
        cache.sync(
            &[u1.clone(), a_interim.clone(), tool_live],
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        assert!(matches!(
            cache.items(),
            [
                VirtualItem::User { .. },
                VirtualItem::Assistant {
                    followed_by_work: true,
                    show_meta: false,
                    reserve_meta: false,
                    ..
                },
                VirtualItem::LiveTail {
                    id: Some(_),
                    active_tool_row: None,
                    ..
                },
                VirtualItem::EndSpacer,
            ]
        ));

        // 3. Final assistant streams after tool completes: LiveTail hidden again; work group
        //    settles; interim still has no meta/reserve; terminal live assistant reserves meta.
        let tool_done = TimelineEntry::Tool {
            id: "t1".into(),
            kind: "command".into(),
            title: "cargo check".into(),
            detail: None,
            status: ItemStatus::Completed,
            output_omitted: false,
        };
        cache.sync(
            &[u1, a_interim, tool_done, a_final],
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        assert!(matches!(
            cache.items(),
            [
                VirtualItem::User { .. },
                VirtualItem::Assistant {
                    show_meta: false,
                    reserve_meta: false,
                    ..
                },
                VirtualItem::WorkGroup { .. },
                VirtualItem::Assistant {
                    show_meta: false,
                    reserve_meta: true,
                    ..
                },
                VirtualItem::EndSpacer,
            ]
        ));
    }

    #[test]
    fn splice_stats_preserves_identity_prefix_and_suffix_across_tail_changes() {
        let mut cache = RowCache::default();
        let u1 = TimelineEntry::User {
            id: "u1".into(),
            text: "Run checks".into(),
            created_by_agent: false,
            sender: None,
            created_at: None,
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some("run-1".into()),
        };
        let a1 = TimelineEntry::Assistant {
            id: "a1".into(),
            markdown: "Checking now.".into(),
            streaming: true,
            created_at: None,
            run_id: Some("run-1".into()),
            status: ItemStatus::Running,
        };
        let t1_live = TimelineEntry::Tool {
            id: "t1".into(),
            kind: "command".into(),
            title: "cargo test".into(),
            detail: None,
            status: ItemStatus::Running,
            output_omitted: false,
        };
        let t1_done = TimelineEntry::Tool {
            id: "t1".into(),
            kind: "command".into(),
            title: "cargo test".into(),
            detail: None,
            status: ItemStatus::Completed,
            output_omitted: false,
        };

        // 1. [User, Assistant, EndSpacer] -> [User, Assistant, LiveTail, EndSpacer]:
        //    Assistant's `next_lead` changes, so it lands at `splice_start`, and its identity
        //    matches -> `remeasure_prefix == 1`; EndSpacer stays in the unchanged suffix.
        cache.sync(
            &[u1.clone(), a1.clone()],
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        let append_stats = cache.sync(
            &[u1.clone(), a1, t1_live],
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        assert_eq!(
            append_stats.splice_start, 1,
            "Assistant starts the changed range"
        );
        assert_eq!(
            append_stats.remeasure_prefix, 1,
            "Assistant keeps its measured height via remeasure_prefix"
        );

        // 2. [User, Assistant(streaming), LiveTail(w:t1), EndSpacer] ->
        //    [User, Assistant(done), WorkGroup(w:t1), EndSpacer]:
        //    Both Assistant and WorkGroup keep the exact same identities (`a:a1`, `w:work-group-t1`),
        //    so item count does not change at all (`old_span == new_span == 2`).
        let a1_done = TimelineEntry::Assistant {
            id: "a1".into(),
            markdown: "Checking now.".into(),
            streaming: false,
            created_at: None,
            run_id: Some("run-1".into()),
            status: ItemStatus::Completed,
        };
        let collapse_stats = cache.sync(
            &[u1, a1_done, t1_done],
            &empty_timings(),
            &empty_checkpoints(),
            false,
            false,
            false,
        );
        assert_eq!(collapse_stats.splice_start, 1);
        assert_eq!(
            collapse_stats.splice_old_end - collapse_stats.splice_start,
            collapse_stats.splice_new_end - collapse_stats.splice_start,
            "LiveTail settling into WorkGroup preserves slot count and identity"
        );
    }

    #[test]
    fn non_trailing_work_group_settles_and_active_tool_surfaces_below_reply() {
        let mut cache = RowCache::default();
        let u1 = TimelineEntry::User {
            id: "u1".into(),
            text: "Monitor the PRs".into(),
            created_by_agent: false,
            sender: None,
            created_at: None,
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some("run-1".into()),
        };
        let th1 = TimelineEntry::Thinking {
            id: "th1".into(),
            text: "Checking lingering task instance.".into(),
            streaming: false,
        };
        let sched = TimelineEntry::Tool {
            id: "t-sched".into(),
            kind: "command".into(),
            title: "schedule".into(),
            detail: None,
            status: ItemStatus::Running,
            output_omitted: false,
        };
        let pulse = TimelineEntry::Assistant {
            id: "a-pulse".into(),
            markdown: "Option 1 pulse: next sweep in 4m.".into(),
            streaming: false,
            created_at: None,
            run_id: Some("run-1".into()),
            status: ItemStatus::Completed,
        };

        // 1. Active turn with a still-running tool followed by an assistant message:
        //    the WorkGroup before the reply settles and the running tool surfaces under `LiveTail`
        //    below the reply.
        cache.sync(
            &[u1.clone(), th1.clone(), sched.clone(), pulse.clone()],
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        assert!(
            matches!(
                cache.items(),
                [
                    VirtualItem::User { .. },
                    VirtualItem::WorkGroup { .. },
                    VirtualItem::Assistant { .. },
                    VirtualItem::LiveTail {
                        id: None,
                        active_tool_row: Some(2),
                        ..
                    },
                    VirtualItem::EndSpacer,
                ]
            ),
            "expected settled WorkGroup above reply and LiveTail(active_tool_row) below, got {:?}",
            cache.items()
        );

        // 2. Idle thread: no LiveTail.
        cache.sync(
            &[u1.clone(), th1.clone(), sched.clone(), pulse.clone()],
            &empty_timings(),
            &empty_checkpoints(),
            false,
            false,
            false,
        );
        assert!(
            matches!(
                cache.items(),
                [
                    VirtualItem::User { .. },
                    VirtualItem::WorkGroup { .. },
                    VirtualItem::Assistant { .. },
                    VirtualItem::EndSpacer,
                ]
            ),
            "idle thread must not show LiveTail, got {:?}",
            cache.items()
        );

        // 3. A stale `Running` tool from a previous turn must never leak into a newer turn's
        //    trailing assistant reply.
        let u2 = TimelineEntry::User {
            id: "u2".into(),
            text: "Next question".into(),
            created_by_agent: false,
            sender: None,
            created_at: None,
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some("run-2".into()),
        };
        let a2 = TimelineEntry::Assistant {
            id: "a2".into(),
            markdown: "Streaming new reply".into(),
            streaming: true,
            created_at: None,
            run_id: Some("run-2".into()),
            status: ItemStatus::Running,
        };
        cache.sync(
            &[u1, th1, sched, pulse, u2, a2],
            &empty_timings(),
            &empty_checkpoints(),
            true,
            false,
            false,
        );
        assert!(
            !cache
                .items()
                .iter()
                .any(|item| matches!(item, VirtualItem::LiveTail { .. })),
            "running tool from an earlier turn must not surface LiveTail below the new turn's reply"
        );
    }
}
