//! Timeline navigation: TOC minimap hover/pin/jump, prompt window jumps, earlier history
//! pagination, tail tracking, and automation metrics.

use gpui_kit::{AvailableSpace, Context, FollowMode, ListOffset, Pixels, Window, px, size};

use super::cache::VirtualItem;
use super::{ChatEvent, ChatView, ThreadOutline, TocEntry};
#[cfg(feature = "automation")]
use super::{TimelineMetrics, toc};

/// Loaded turns left above the reader when an older page is requested.
const PREFETCH_TURNS: usize = 6;
/// Conservative vertical runway (px) kept above the viewport before prefetching an older page,
/// sized to absorb ~2s of delayed multi-chunk server responses during continuous scrolling.
const PREFETCH_RUNWAY_PX: f32 = 3_200.0;
/// Upper bound on viewport-scaled prefetch runway (px).
const PREFETCH_RUNWAY_MAX_PX: f32 = 4_000.0;

/// A virtual list index is only valid for a single layout. Keep the underlying item instead.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReadingPosition {
    pub(crate) item: String,
    pub(crate) offset: Pixels,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum HistoryAction {
    Outline,
    Scrolled,
    Older,
    Newer,
    Prompt(String),
    Latest,
    Retry,
}

pub(super) const HISTORY_ERROR: &str = "Could not load messages";

impl ChatView {
    /// Updates which sampled tick slot is hovered on the left-edge minimap rail.
    pub(super) fn set_toc_hovered_slot(
        &mut self,
        slot: usize,
        hovered: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let next = if hovered {
            Some(slot)
        } else if self.toc_hovered_slot == Some(slot) {
            None
        } else {
            self.toc_hovered_slot
        };
        if self.toc_hovered_slot != next {
            self.toc_hovered_slot = next;
            cx.notify();
        }
    }

    /// Clears minimap hover when the pointer leaves the minimap column.
    pub(super) fn clear_toc_hover(&mut self, cx: &mut Context<'_, Self>) {
        if self.toc_hovered_slot.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn set_outline(
        &mut self,
        outline: Option<std::sync::Arc<ThreadOutline>>,
        cx: &mut Context<'_, Self>,
    ) {
        let changed = match (&self.whole_outline, &outline) {
            (Some(a), Some(b)) => !std::sync::Arc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        if changed {
            self.whole_outline = outline;
            self.toc_hovered_slot = None;
            self.toc_pinned_slot = None;
            cx.notify();
        }
    }

    pub(super) fn toc_entries(&self) -> &[TocEntry] {
        self.whole_outline
            .as_ref()
            .map_or_else(|| self.cache.toc(), |outline| outline.markers.as_slice())
    }

    fn prompt_index(&self, id: &str) -> Option<usize> {
        self.cache.items().iter().position(|item| matches!(item, VirtualItem::User { row_idx, .. } if self.cache.rows()[*row_idx].entry.id() == id))
    }

    fn history_action(&self, action: HistoryAction, cx: &mut Context<'_, Self>) {
        if let Some(thread) = self.thread_id.clone() {
            cx.emit(ChatEvent::History { thread, action });
        }
    }

    pub(super) fn request_outline(&self, cx: &mut Context<'_, Self>) {
        if self.has_more_history || self.has_newer_history || self.whole_outline.is_some() {
            self.history_action(HistoryAction::Outline, cx);
        }
    }

    pub(super) fn jump_to_prompt(&mut self, id: &str, cx: &mut Context<'_, Self>) -> Option<usize> {
        self.set_error(None, cx);
        let index = self.prompt_index(id);
        if index.is_some() {
            self.show_prompt(id, cx);
        }
        self.history_action(HistoryAction::Prompt(id.to_owned()), cx);
        index
    }

    fn item_index_for_entry(&self, entry_id: &str) -> Option<usize> {
        let row = self
            .cache
            .rows()
            .iter()
            .position(|row| row.entry.id() == entry_id)?;
        self.cache
            .items()
            .iter()
            .position(|item| item.rows().is_some_and(|range| range.contains(&row)))
    }

    fn older_evict_item_ix(&self) -> Option<usize> {
        let id = self.older_evict_entry_id.as_deref()?;
        let row = self
            .cache
            .rows()
            .iter()
            .position(|row| row.entry.id() == id)?;
        // Only treat an item as the eviction boundary if it starts at `id`; a WorkGroup that
        // merged earlier rows from the previous page must not block prefetching.
        self.cache
            .items()
            .iter()
            .position(|item| item.rows().is_some_and(|range| range.start == row))
    }

    /// The top row may be a control, or contain several consecutive work items.
    ///
    /// When the top visible list item is a synthetic row (such as `LoadEarlier`), `offset` is
    /// negative (`viewport_top - item_top`), recording how far below the viewport top the first
    /// real item sits so splice/measurement restores its exact screen Y.
    pub(crate) fn reading_position(&self) -> Option<ReadingPosition> {
        if self.is_at_bottom() {
            return None;
        }
        if let Some(pending) = self.pending_anchor.borrow().as_ref()
            && self
                .cache
                .rows()
                .iter()
                .any(|row| row.entry.id() == pending.item)
        {
            return Some(pending.clone());
        }
        let top = self.list_state.logical_scroll_top();
        let items = self.cache.items();
        let (ix, row) = items
            .iter()
            .enumerate()
            .skip(top.item_ix)
            .chain(items.iter().enumerate().take(top.item_ix).rev())
            .find_map(|(ix, item)| Some((ix, item.rows()?.start)))?;
        let offset = if ix == top.item_ix {
            top.offset_in_item
        } else if ix > top.item_ix {
            let viewport_top = self.list_state.viewport_bounds().top();
            self.list_state
                .bounds_for_item(ix)
                .map(|bounds| viewport_top - bounds.top())
                .or_else(|| {
                    self.list_state
                        .bounds_for_item(ix - 1)
                        .map(|bounds| viewport_top - bounds.bottom())
                })
                .unwrap_or(px(0.))
        } else {
            px(0.)
        };
        Some(ReadingPosition {
            item: self.cache.rows()[row].entry.id().to_owned(),
            offset,
        })
    }

    pub(crate) fn restore_position(&self, position: &ReadingPosition) -> bool {
        let Some(item_ix) = self.item_index_for_entry(&position.item) else {
            return false;
        };
        // Keep `FollowMode::Normal` while reading away from the live tail or loading earlier
        // history so `gpui-pre` cannot auto-re-engage tail-follow on layout passes or short tails.
        self.list_state.set_follow_mode(
            if self.has_newer_history || self.scroll_pinned_away || self.loading_earlier {
                FollowMode::Normal
            } else {
                FollowMode::Tail
            },
        );
        if position.offset < px(0.) && item_ix > 0 {
            *self.pending_anchor.borrow_mut() = Some(position.clone());
            // Stop tail-following immediately and provide a valid fallback before layout.
            self.list_state.scroll_to(ListOffset {
                item_ix,
                offset_in_item: px(0.),
            });
        } else {
            *self.pending_anchor.borrow_mut() = None;
            self.list_state.scroll_to(ListOffset {
                item_ix,
                offset_in_item: position.offset.max(px(0.)),
            });
        }
        true
    }

    /// Resolves a negative-offset reading anchor right before `List::prepaint` by measuring only
    /// the newly spliced items immediately above the anchored row. Runs inside `window.transact`
    /// so speculative layout leaves no stale hitboxes or dispatch state, and releases the
    /// [`ChatView`] entity borrow before each `layout_as_root` call just as `List` does.
    pub(super) fn resolve_pending_anchor(
        view: &gpui_kit::WeakEntity<Self>,
        list_width: Pixels,
        window: &mut Window,
        cx: &mut gpui_kit::App,
    ) {
        if list_width <= px(0.) {
            return;
        }
        let Ok(Some((list_state, item_ix, gap))) = view.update(cx, |this, _| {
            let position = this.pending_anchor.borrow_mut().take()?;
            if position.offset >= px(0.) {
                return None;
            }
            let item_ix = this.item_index_for_entry(&position.item)?;
            Some((this.list_state.clone(), item_ix, -position.offset))
        }) else {
            return;
        };
        if item_ix == 0 {
            list_state.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
            return;
        }
        let available = size(
            AvailableSpace::Definite(list_width),
            AvailableSpace::MinContent,
        );
        let resolved = window.transact(|window| -> Result<(), ListOffset> {
            let mut remaining = gap;
            let mut top_ix = item_ix;
            let mut top_offset = px(0.);
            while remaining > px(0.) && top_ix > 0 {
                top_ix -= 1;
                let Ok(mut element) = view.update(cx, |this, cx| {
                    this.thumb_scale = window.scale_factor();
                    this.render_virtual_item(top_ix, window, cx)
                }) else {
                    break;
                };
                let item_size = element.layout_as_root(available, window, cx);
                if item_size.height >= remaining {
                    top_offset = item_size.height - remaining;
                    remaining = px(0.);
                } else {
                    remaining -= item_size.height;
                }
            }
            if remaining > px(0.) {
                top_ix = 0;
                top_offset = px(0.);
            }
            Err(ListOffset {
                item_ix: top_ix,
                offset_in_item: top_offset,
            })
        });
        if let Err(scroll_top) = resolved {
            list_state.scroll_to(scroll_top);
        }
    }

    pub(crate) fn show_prompt(&mut self, id: &str, cx: &mut Context<'_, Self>) {
        if let Some(index) = self.prompt_index(id) {
            self.anchored_prompt = Some(id.to_owned());
            self.jump_to_toc_item(index, cx);
        }
    }

    /// Pins or unpins the minimap preview on the active tick (used by automation / inspection).
    #[cfg(feature = "automation")]
    pub(crate) fn set_toc_pinned(&mut self, pinned: bool, cx: &mut Context<'_, Self>) {
        let next = if pinned {
            self.request_outline(cx);
            let active = self.active_toc_index();
            let sampled = toc::sample_tick_indices(self.toc_entries().len(), active);
            active
                .and_then(|idx| sampled.iter().position(|&s| s == idx))
                .or_else(|| (!sampled.is_empty()).then_some(0))
        } else {
            None
        };
        if self.toc_pinned_slot != next {
            self.toc_pinned_slot = next;
            cx.notify();
        }
    }

    /// Jumps directly to virtual list item `item_index` (disabling tail follow).
    pub(super) fn jump_to_toc_item(&mut self, item_index: usize, cx: &mut Context<'_, Self>) {
        if item_index >= self.cache.items().len() {
            return;
        }
        *self.pending_anchor.get_mut() = None;
        self.scroll_pinned_away = true;
        self.list_state.set_follow_mode(FollowMode::Normal);
        self.list_state.scroll_to(ListOffset {
            item_ix: item_index,
            offset_in_item: px(0.0),
        });
        cx.notify();
    }

    /// Jumps to 1-based user turn number (automation & keyboard navigation).
    #[cfg(feature = "automation")]
    pub(crate) fn jump_to_toc_turn(
        &mut self,
        turn_number: usize,
        cx: &mut Context<'_, Self>,
    ) -> Result<Option<usize>, String> {
        let Some(entry) = self
            .toc_entries()
            .iter()
            .find(|entry| entry.turn_number == turn_number)
        else {
            return Err(format!(
                "turn {turn_number} out of range (1..={})",
                self.toc_entries().len()
            ));
        };
        let id = entry.entry_id.clone();
        Ok(self.jump_to_prompt(&id, cx))
    }

    pub(crate) fn scroll_to_latest(&mut self, cx: &mut Context<'_, Self>) {
        self.set_error(None, cx);
        if !self.has_newer_history {
            self.follow_latest(cx);
        }
        self.history_action(HistoryAction::Latest, cx);
    }

    pub(crate) fn follow_latest(&mut self, cx: &mut Context<'_, Self>) {
        self.anchored_prompt = None;
        self.scroll_pinned_away = false;
        self.last_scroll_up = false;
        *self.pending_anchor.get_mut() = None;
        self.list_state.set_follow_mode(FollowMode::Tail);
        self.list_state.scroll_to_end();
        self.last_observed_scroll_top = self.list_state.logical_scroll_top();
        cx.notify();
    }

    pub(super) fn retry_history(&mut self, cx: &mut Context<'_, Self>) {
        self.history_action(HistoryAction::Retry, cx);
    }

    pub(crate) fn history_error(&mut self, failed: bool, cx: &mut Context<'_, Self>) {
        if failed {
            self.set_error(Some(HISTORY_ERROR.to_owned()), cx);
        } else if self.error_banner.as_deref() == Some(HISTORY_ERROR) {
            self.set_error(None, cx);
        }
    }

    pub(super) fn request_earlier_history(&mut self, cx: &mut Context<'_, Self>) {
        if self.has_more_history && !self.loading_earlier && !self.loading_newer {
            self.scroll_pinned_away = true;
            self.list_state.set_follow_mode(FollowMode::Normal);
            self.history_action(HistoryAction::Older, cx);
        }
    }

    fn should_prefetch_older(&self) -> bool {
        let top = self.list_state.logical_scroll_top();
        if top.item_ix == 0 {
            return true;
        }
        if let Some(evict_ix) = self.older_evict_item_ix() {
            if top.item_ix >= evict_ix {
                return false;
            }
            if top.item_ix > 1 && self.list_state.item_is_below_viewport(evict_ix) == Some(false) {
                return false;
            }
        }
        // Includes 0 (oversized partial turn whose prompt has not loaded yet).
        if self.cache.turns_above(top.item_ix) <= PREFETCH_TURNS {
            return true;
        }
        let viewport_h = f32::from(self.list_state.viewport_bounds().size.height);
        let runway_px = (viewport_h * 4.0).clamp(PREFETCH_RUNWAY_PX, PREFETCH_RUNWAY_MAX_PX);
        let scrolled_in_top = f32::from(top.offset_in_item).max(0.0);
        let height_above =
            self.cache.estimated_height_above(top.item_ix, runway_px) + scrolled_in_top;
        height_above <= runway_px
    }

    /// Only actual user scrolling requests pages. Layout, opening and a page arriving don't.
    /// Older pages are requested early enough (by turns or estimated vertical runway above the
    /// reader, including inside an oversized partial turn) that delayed pages normally land
    /// before the top is reached, without evicting the page the reader is currently viewing.
    pub(super) fn timeline_scrolled(&mut self, cx: &mut Context<'_, Self>) {
        if !self.has_thread || self.draft.is_some() {
            return;
        }
        self.anchored_prompt = None;
        *self.pending_anchor.get_mut() = None;
        let top = self.list_state.logical_scroll_top();
        self.last_observed_scroll_top = top;
        // Re-engage tail-follow only on an explicit downward scroll back to the bottom of the
        // live tail (never on an upward scroll or while sitting at item 0 of a short tail with
        // older history still above).
        if !self.last_scroll_up
            && !self.has_newer_history
            && self.list_state.is_scrolled_to_end() == Some(true)
            && (!self.has_more_history || top.item_ix > 0 || top.offset_in_item > px(0.0))
        {
            self.scroll_pinned_away = false;
            self.list_state.set_follow_mode(FollowMode::Tail);
        }
        let idle = !self.loading_earlier && !self.loading_newer;
        let near_end = self
            .list_state
            .item_is_below_viewport(self.cache.items().len().saturating_sub(3))
            == Some(false);
        let action = if idle && self.has_newer_history && near_end {
            HistoryAction::Newer
        } else if idle
            && self.has_more_history
            && !self.list_state.is_following_tail()
            && self.should_prefetch_older()
        {
            HistoryAction::Older
        } else {
            HistoryAction::Scrolled
        };
        self.history_action(action, cx);
    }

    pub(super) fn is_at_bottom(&self) -> bool {
        if self.has_newer_history || self.scroll_pinned_away || self.loading_earlier {
            return false;
        }
        self.cache.items().is_empty()
            || self.list_state.is_following_tail()
            || self.list_state.is_scrolled_to_end() == Some(true)
    }

    /// Index into the displayed outline for the turn at the top of the viewport.
    pub(super) fn active_toc_index(&self) -> Option<usize> {
        let entries = self.toc_entries();
        if self.anchored_prompt.is_none() && self.is_at_bottom() {
            return entries.len().checked_sub(1);
        }
        let top = self.list_state.logical_scroll_top().item_ix;
        match &self.whole_outline {
            Some(outline) => self.cache.active_outline_index(top, outline),
            None => self.cache.active_toc_index(top),
        }
    }

    /// Returns diagnostic metrics for the virtualized timeline & TOC rail.
    #[cfg(feature = "automation")]
    pub(crate) fn timeline_metrics(&self) -> TimelineMetrics {
        let top = self.list_state.logical_scroll_top();
        let active_toc_turn = self
            .active_toc_index()
            .and_then(|idx| self.toc_entries().get(idx))
            .map(|entry| entry.turn_number);
        TimelineMetrics {
            total_entries: self.cache.rows().len(),
            virtual_items: self.cache.items().len(),
            toc_turns: self.toc_entries().len(),
            anchor_prompt: self.anchored_prompt.clone(),
            top_prompt: self.cache.prompt_at(top.item_ix).map(str::to_owned),
            jump_error: self.error_banner.clone(),
            parsed_markdown_rows: self.cache.parsed_markdown_count(),
            active_toc_turn,
            scroll_top_item: top.item_ix,
            following_tail: self.list_state.is_following_tail(),
            at_bottom: self.is_at_bottom(),
            toc_open: self.toc_hovered_slot.is_some() || self.toc_pinned_slot.is_some(),
        }
    }

    /// The list items painted from the top of the viewport down, with their window Y and the
    /// start of their text, for the automation hook (`{"cmd":"painted"}`).
    #[cfg(feature = "automation")]
    pub(crate) fn painted_items(&self) -> serde_json::Value {
        let top = self.list_state.logical_scroll_top();
        let items = self.cache.items();
        let rows = self.cache.rows();
        let mut painted = Vec::new();
        for ix in top.item_ix..items.len() {
            let Some(bounds) = self.list_state.bounds_for_item(ix) else {
                break;
            };
            let item = &items[ix];
            let first = item.rows().and_then(|range| rows.get(range.start));
            let text = first.map_or("", |row| match &row.entry {
                conn_state::TimelineEntry::User { text, .. } => text.as_str(),
                conn_state::TimelineEntry::Assistant { markdown, .. } => markdown.as_str(),
                _ => "",
            });
            painted.push(serde_json::json!({
                "ix": ix,
                "key": item.stable_key(rows),
                "row": first.map(|row| row.entry.id()),
                "top": f32::from(bounds.top()),
                "bottom": f32::from(bounds.bottom()),
                "text": text.chars().take(80).collect::<String>(),
            }));
            if painted.len() >= 40 {
                break;
            }
        }
        let load_earlier_visible = top.item_ix == 0
            && matches!(items.first(), Some(VirtualItem::LoadEarlier { .. }))
            && !painted.is_empty();
        serde_json::json!({
            "topItem": top.item_ix,
            "offsetInItem": f32::from(top.offset_in_item),
            "loadEarlierVisible": load_earlier_visible,
            "loadingEarlier": self.loading_earlier,
            "rows": painted,
        })
    }

    /// The composer's text, for the automation hook.
    #[cfg(feature = "automation")]
    pub(crate) fn composer_text(&self, cx: &gpui_kit::App) -> String {
        self.composer.read(cx).text_for_automation(cx)
    }
}
