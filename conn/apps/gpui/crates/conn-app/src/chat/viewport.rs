//! Single-owner scroll and viewport controller for the chat timeline.
//!
//! Invariants:
//! 1. [`ListState`] stays in `ListAlignment::Top` and `FollowMode::Normal` for its entire
//!    lifetime. [`ScrollMode`] is the sole source of truth for tail-following vs reading.
//! 2. Only explicit user intent (wheel, scrollbar drag/click, TOC jump, send, thread switch,
//!    selection drag) changes [`ScrollMode`]. Streaming, resizing, folding, and history arrival
//!    never change it.
//! 3. All structural mutations to [`ListState`] (`reset`, `splice`, `remeasure_items`) happen
//!    exclusively at the frame boundary inside [`TimelineViewport::commit`], immediately before
//!    `List::prepaint`. Between frames, GPUI's painted wheel listener therefore always runs
//!    against the exact tree revision it painted.
//! 4. A lightweight [`RowStamp`] snapshot of the committed tree lives alongside [`ListState`], so
//!    `reading_position()` and bounds queries between sync and paint always map through the
//!    committed indices rather than the unpainted desired cache.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::scroll::ScrollbarHandle;
use gpui_kit::{Bounds, FollowMode, ListAlignment, ListOffset, ListState, Pixels, Point, Size, px};

use super::LIST_OVERDRAW_PX;
use super::navigation::ReadingPosition;

/// The reader's scroll intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScrollMode {
    /// Pinned to the live tail. Every prepaint calls `scroll_to_end()`.
    Follow,
    /// Anchored to a reading position. Changes below the anchor never move the viewport.
    Anchored,
}

/// One-shot navigation request consumed at the next frame-boundary commit.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum PendingNav {
    /// Restore a saved or captured reading position (supports negative offsets for `LoadEarlier`).
    Restore(ReadingPosition),
    /// Jump to the top of the item owning `entry_id`.
    Entry(String),
    /// Jump directly to a list offset (used by deterministic tests).
    #[cfg(test)]
    RawOffset(ListOffset),
}

/// Lightweight snapshot of one row in the currently committed `ListState`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RowStamp {
    /// Stable identity key for splice reconciliation (e.g. `"u:u-1"`, `"w:work-group-1"`, `"end"`).
    pub(super) identity: String,
    /// Height-affecting layout key (identity + content revision + spacing + expanded shape).
    pub(super) layout_key: String,
    /// First durable entry ID owned by this item, for `ReadingPosition` anchoring (`None` for
    /// synthetic rows like `LoadEarlier`, `ChangedFiles`, `WorktreeSetup`, `EndSpacer`).
    pub(super) anchor_entry_id: Option<String>,
    /// All entry IDs represented by this item (used to resolve `Restore` / `Entry` targets).
    pub(super) entry_ids: Vec<String>,
    /// True for the trailing `EndSpacer` item.
    pub(super) is_end_spacer: bool,
}

impl RowStamp {
    pub(super) fn owns_entry(&self, entry_id: &str) -> bool {
        self.anchor_entry_id.as_deref() == Some(entry_id)
            || self.entry_ids.iter().any(|id| id == entry_id)
    }
}

/// Outcome of handling a wheel event after GPUI's native `List` wheel listener has run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WheelOutcome {
    /// Mode changed (caller should `cx.notify()`).
    pub(super) mode_changed: bool,
    /// Direction the user scrolled (`Some(true)` = up/older, `Some(false)` = down/newer).
    pub(super) scrolled_up: Option<bool>,
}

/// Outcome of draining pending scrollbar drag/click signals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ScrollbarOutcome {
    pub(super) mode_changed: bool,
    pub(super) scrolled_up: Option<bool>,
}

/// Result of [`TimelineViewport::commit`].
#[derive(Clone, Debug)]
pub(super) struct CommitOutcome {
    /// If a negative-offset reading position (e.g. paused on `LoadEarlier`) must be resolved by
    /// measuring predecessor heights outside the `ChatView` borrow before `List::prepaint`.
    pub(super) negative_anchor: Option<(ListState, usize, Pixels)>,
    /// Whether `scroll_to_end()` should be called immediately after any negative-anchor resolution
    /// (true iff `mode == Follow && !has_newer_history`).
    pub(super) follow_end: bool,
}

/// Shared signal cell written by [`TimelineScrollbar`] (whose `ScrollbarHandle` methods do not
/// receive `&mut ChatView`) and consumed synchronously by [`TimelineViewport`].
#[derive(Clone, Copy, Debug, Default)]
struct ScrollbarSignal {
    dragging: bool,
    drag_max_y: f32,
    last_offset_y: f32,
    last_at_end: bool,
    pending_mode: Option<ScrollMode>,
    pending_scrolled_up: Option<bool>,
}

/// `ScrollbarHandle` adapter for `vertical_scrollbar` that forwards drags and track clicks to
/// GPUI's `ListState` while reporting exact drag/click intent to [`TimelineViewport`].
#[derive(Clone)]
pub(super) struct TimelineScrollbar {
    list: ListState,
    signal: Rc<Cell<ScrollbarSignal>>,
}

impl ScrollbarHandle for TimelineScrollbar {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.list.viewport_bounds()
    }

    fn offset(&self) -> Point<Pixels> {
        self.list.scroll_px_offset_for_scrollbar()
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        let mut sig = self.signal.get();
        let prev_y = f32::from(self.list.scroll_px_offset_for_scrollbar().y);
        let max_y = if sig.dragging {
            sig.drag_max_y
        } else {
            f32::from(self.list.max_offset_for_scrollbar().y)
        };
        let next_y = f32::from(offset.y);
        let at_end = max_y <= 0.5 || next_y <= -(max_y - 2.0);
        let moved_up = next_y > prev_y + 0.5;
        let moved_down = next_y < prev_y - 0.5;

        self.list.set_offset_from_scrollbar(offset);

        sig.last_offset_y = next_y;
        sig.last_at_end = at_end;
        if sig.dragging {
            sig.pending_mode = Some(ScrollMode::Anchored);
            if moved_up {
                sig.pending_scrolled_up = Some(true);
            } else if moved_down {
                sig.pending_scrolled_up = Some(false);
            }
        } else {
            // Track click without `start_drag`: update intent directly.
            sig.pending_mode = Some(if at_end {
                ScrollMode::Follow
            } else {
                ScrollMode::Anchored
            });
            if moved_up {
                sig.pending_scrolled_up = Some(true);
            } else if moved_down {
                sig.pending_scrolled_up = Some(false);
            }
        }
        self.signal.set(sig);
    }

    fn content_size(&self) -> Size<Pixels> {
        self.list.viewport_bounds().size + self.list.max_offset_for_scrollbar().into()
    }

    fn start_drag(&self) {
        self.list.scrollbar_drag_started();
        let max_y = f32::from(self.list.max_offset_for_scrollbar().y);
        let cur_y = f32::from(self.list.scroll_px_offset_for_scrollbar().y);
        let at_end = max_y <= 0.5 || cur_y <= -(max_y - 2.0);
        self.signal.set(ScrollbarSignal {
            dragging: true,
            drag_max_y: max_y,
            last_offset_y: cur_y,
            last_at_end: at_end,
            pending_mode: Some(ScrollMode::Anchored),
            pending_scrolled_up: None,
        });
    }

    fn end_drag(&self) {
        let mut sig = self.signal.get();
        self.list.scrollbar_drag_ended();
        sig.dragging = false;
        sig.pending_mode = Some(if sig.last_at_end {
            ScrollMode::Follow
        } else {
            ScrollMode::Anchored
        });
        self.signal.set(sig);
    }
}

/// Single owner of the timeline's `ListState`, committed index, and scroll intent.
pub(super) struct TimelineViewport {
    list: ListState,
    mode: Cell<ScrollMode>,
    /// Snapshot of rows currently committed to `list`.
    committed: Vec<RowStamp>,
    /// True when the next frame commit must reset `list` (thread switch / empty->loaded).
    needs_reset: bool,
    /// True when the next frame commit must remeasure all rows (theme appearance / lane width).
    remeasure_all: bool,
    /// Entry/item IDs whose height changed without changing cache structure (expand/diagram/detail).
    dirty_ids: RefCell<HashSet<String>>,
    /// One-shot navigation request consumed on next commit.
    pending_nav: RefCell<Option<PendingNav>>,
    /// Shared scrollbar drag/click channel.
    scrollbar_signal: Rc<Cell<ScrollbarSignal>>,
    /// True when the desired cache has uncommitted updates.
    dirty: Cell<bool>,
}

impl TimelineViewport {
    pub(super) fn new() -> Self {
        let list = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW_PX));
        // Always `Normal`: GPUI never auto-resumes or hijacks tail-follow behind our back.
        list.set_follow_mode(FollowMode::Normal);
        Self {
            list,
            mode: Cell::new(ScrollMode::Follow),
            committed: Vec::new(),
            needs_reset: false,
            remeasure_all: false,
            dirty_ids: RefCell::new(HashSet::new()),
            pending_nav: RefCell::new(None),
            scrollbar_signal: Rc::new(Cell::new(ScrollbarSignal::default())),
            dirty: Cell::new(false),
        }
    }

    /// Read-only access to the underlying `ListState` (for `list(...)` and metric queries).
    pub(super) fn list(&self) -> &ListState {
        &self.list
    }

    /// Returns a `ScrollbarHandle` adapter for `vertical_scrollbar`.
    pub(super) fn scrollbar_handle(&self) -> TimelineScrollbar {
        TimelineScrollbar {
            list: self.list.clone(),
            signal: Rc::clone(&self.scrollbar_signal),
        }
    }

    pub(super) fn is_following(&self) -> bool {
        self.mode.get() == ScrollMode::Follow
    }

    pub(super) fn committed(&self) -> &[RowStamp] {
        &self.committed
    }

    pub(super) fn mark_dirty(&self) {
        self.dirty.set(true);
    }

    /// Marks the viewport for a clean reset on the next frame (thread switch or cleared thread).
    pub(super) fn reset_for_thread(&mut self, follow: bool) {
        self.needs_reset = true;
        self.dirty.set(true);
        self.remeasure_all = false;
        self.dirty_ids.get_mut().clear();
        *self.pending_nav.get_mut() = None;
        self.scrollbar_signal.set(ScrollbarSignal::default());
        self.mode.set(if follow {
            ScrollMode::Follow
        } else {
            ScrollMode::Anchored
        });
    }

    /// Clears the list immediately when leaving a thread (`clear_thread` / empty thread).
    pub(super) fn clear_now(&mut self) {
        self.committed.clear();
        self.list.reset(0);
        self.list.set_follow_mode(FollowMode::Normal);
        self.needs_reset = false;
        self.dirty.set(false);
        self.remeasure_all = false;
        self.dirty_ids.get_mut().clear();
        *self.pending_nav.get_mut() = None;
        self.scrollbar_signal.set(ScrollbarSignal::default());
        self.mode.set(ScrollMode::Follow);
    }

    pub(super) fn mark_remeasure_all(&mut self) {
        self.remeasure_all = true;
        self.dirty.set(true);
    }

    pub(super) fn mark_remeasure_id(&self, id: impl Into<String>) {
        self.dirty_ids.borrow_mut().insert(id.into());
        self.dirty.set(true);
    }

    /// Explicitly engages tail-following (e.g. send, "Latest" pill, return to live tail).
    pub(super) fn follow(&self) {
        self.mode.set(ScrollMode::Follow);
        *self.pending_nav.borrow_mut() = None;
        self.dirty.set(true);
    }

    /// Explicitly detaches from tail-following without moving the current scroll offset.
    pub(super) fn anchor(&self) {
        self.mode.set(ScrollMode::Anchored);
    }

    /// Queues a one-shot navigation target and switches to [`ScrollMode::Anchored`].
    pub(super) fn queue_nav(&self, nav: PendingNav) {
        self.mode.set(ScrollMode::Anchored);
        *self.pending_nav.borrow_mut() = Some(nav);
        self.dirty.set(true);
    }

    /// Applies an incremental scroll delta from transcript selection edge auto-scroll.
    pub(super) fn scroll_by_selection(&self, delta: Pixels) {
        if delta == px(0.0) {
            return;
        }
        *self.pending_nav.borrow_mut() = None;
        if delta < px(0.0) {
            self.mode.set(ScrollMode::Anchored);
        }
        self.list.scroll_by(delta);
    }

    /// Applies an incremental scroll delta from test helpers.
    #[cfg(test)]
    pub(super) fn scroll_by_for_test(&self, delta: Pixels) {
        *self.pending_nav.borrow_mut() = None;
        if delta < px(0.0) {
            self.mode.set(ScrollMode::Anchored);
        }
        self.list.scroll_by(delta);
    }

    /// Handles a wheel event *after* GPUI's native `List` wheel listener has run in bubble phase.
    pub(super) fn on_wheel(
        &self,
        dy: Pixels,
        has_more_history: bool,
        has_newer_history: bool,
    ) -> WheelOutcome {
        if dy == px(0.0) {
            return WheelOutcome::default();
        }
        let prev_mode = self.mode.get();
        if dy > px(0.0) {
            // Upward wheel (toward older messages).
            *self.pending_nav.borrow_mut() = None;
            let max_y = f32::from(self.list.max_offset_for_scrollbar().y);
            let can_scroll_or_page = max_y > 0.5 || has_more_history;
            if can_scroll_or_page {
                self.mode.set(ScrollMode::Anchored);
            }
            WheelOutcome {
                mode_changed: self.mode.get() != prev_mode,
                scrolled_up: Some(true),
            }
        } else {
            // Downward wheel (toward newer messages).
            *self.pending_nav.borrow_mut() = None;
            if !has_newer_history && self.viewport_at_end() {
                self.mode.set(ScrollMode::Follow);
            }
            WheelOutcome {
                mode_changed: self.mode.get() != prev_mode,
                scrolled_up: Some(false),
            }
        }
    }

    /// Drains any pending drag/click intent recorded by [`TimelineScrollbar`].
    pub(super) fn consume_scrollbar_events(&self, has_newer_history: bool) -> ScrollbarOutcome {
        let mut sig = self.scrollbar_signal.get();
        let pending_mode = sig.pending_mode.take();
        let scrolled_up = sig.pending_scrolled_up.take();
        if pending_mode.is_none() && scrolled_up.is_none() {
            return ScrollbarOutcome::default();
        }
        self.scrollbar_signal.set(sig);
        let prev_mode = self.mode.get();
        if let Some(next_mode) = pending_mode {
            *self.pending_nav.borrow_mut() = None;
            self.mode.set(if has_newer_history {
                ScrollMode::Anchored
            } else {
                next_mode
            });
        }
        ScrollbarOutcome {
            mode_changed: self.mode.get() != prev_mode,
            scrolled_up,
        }
    }

    /// True when the committed list's final item (`EndSpacer`) sits at or above the viewport bottom.
    pub(super) fn viewport_at_end(&self) -> bool {
        let count = self.committed.len();
        if count == 0 {
            return true;
        }
        if self.list.is_scrolled_to_end() == Some(true) {
            return true;
        }
        let top = self.list.logical_scroll_top();
        if top.item_ix >= count {
            return true;
        }
        let viewport = self.list.viewport_bounds();
        if viewport.size.height <= px(0.0) {
            return false;
        }
        self.list
            .bounds_for_item(count - 1)
            .is_some_and(|bounds| bounds.bottom() <= viewport.bottom() + px(4.0))
    }

    /// Captures the reader's current content-anchored reading position from the committed tree.
    ///
    /// Returns `None` while following the live tail (matches historical `reading_position()` contract).
    pub(super) fn reading_position(&self) -> Option<ReadingPosition> {
        if self.mode.get() == ScrollMode::Follow {
            return None;
        }
        if let Some(PendingNav::Restore(pos)) = self.pending_nav.borrow().as_ref() {
            return Some(pos.clone());
        }
        self.capture_committed_position()
    }

    /// Captures a content-anchored [`ReadingPosition`] from the currently committed `ListState`
    /// regardless of [`ScrollMode`] (used internally before structural diffs).
    fn capture_committed_position(&self) -> Option<ReadingPosition> {
        if self.committed.is_empty() {
            return None;
        }
        let top = self.list.logical_scroll_top();
        let top_ix = top.item_ix.min(self.committed.len().saturating_sub(1));

        // Prefer the first real item at or after `top_ix`.
        let forward = self
            .committed
            .iter()
            .enumerate()
            .skip(top_ix)
            .find_map(|(ix, stamp)| Some((ix, stamp.anchor_entry_id.as_ref()?)));

        if let Some((ix, entry_id)) = forward {
            let offset = if ix == top_ix {
                top.offset_in_item
            } else {
                // `top_ix` is a synthetic row (e.g. `LoadEarlier`): measure how far below the
                // viewport top this real item starts so it stays at the exact same screen Y.
                let viewport_top = self.list.viewport_bounds().top();
                if let Some(item_bounds) = self.list.bounds_for_item(ix) {
                    viewport_top - item_bounds.top()
                } else if let Some(top_bounds) = self.list.bounds_for_item(top_ix) {
                    top.offset_in_item - top_bounds.size.height
                } else {
                    px(0.0)
                }
            };
            return Some(ReadingPosition {
                item: entry_id.clone(),
                offset,
            });
        }

        // Fallback: no real item at or after `top_ix` (e.g. top is `EndSpacer`). Anchor to the
        // last real item above `top_ix` using its actual measured screen offset when available.
        let (ix, entry_id) = self.committed[..top_ix]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(ix, stamp)| Some((ix, stamp.anchor_entry_id.as_ref()?)))?;
        let offset = self
            .list
            .bounds_for_item(ix)
            .map(|bounds| self.list.viewport_bounds().top() - bounds.top())
            .unwrap_or(px(0.0));
        Some(ReadingPosition {
            item: entry_id.clone(),
            offset,
        })
    }

    /// Commits desired row stamps and geometry changes to `ListState` at the frame boundary,
    /// immediately before `List::prepaint`.
    pub(super) fn commit(
        &mut self,
        desired: Vec<RowStamp>,
        end_height_changed: bool,
        lane_width_changed: bool,
        has_newer_history: bool,
    ) -> CommitOutcome {
        if has_newer_history && self.mode.get() == ScrollMode::Follow {
            self.mode.set(ScrollMode::Anchored);
        }
        let follow_end = self.mode.get() == ScrollMode::Follow && !has_newer_history;

        let needs_work = self.dirty.get()
            || self.needs_reset
            || self.remeasure_all
            || !self.dirty_ids.get_mut().is_empty()
            || self.pending_nav.get_mut().is_some()
            || end_height_changed
            || lane_width_changed
            || self.committed.len() != desired.len();

        if !needs_work {
            return CommitOutcome {
                negative_anchor: None,
                follow_end,
            };
        }

        // Snapshot the current reading anchor *before* mutating `ListState`, only when anchored
        // and no explicit navigation command will override it.
        let pre_top = self.list.logical_scroll_top();
        let pre_top_stamp = self.committed.get(pre_top.item_ix).cloned();
        let pre_position = if self.mode.get() == ScrollMode::Anchored
            && self.pending_nav.get_mut().is_none()
            && !self.needs_reset
        {
            self.capture_committed_position()
        } else {
            None
        };

        let did_reset = self.needs_reset || self.committed.is_empty() || desired.is_empty();
        if did_reset {
            self.list.reset(desired.len());
            self.list.set_follow_mode(FollowMode::Normal);
            self.needs_reset = false;
        } else {
            self.reconcile_stamps(&desired, end_height_changed);
        }

        if !did_reset && (self.remeasure_all || lane_width_changed) && !desired.is_empty() {
            #[cfg(test)]
            crate::render_stats::rendered(|c| &mut c.timeline_remeasure);
            self.list.remeasure_items(0..desired.len());
        } else if !did_reset && !self.dirty_ids.get_mut().is_empty() {
            let dirty_ids = std::mem::take(self.dirty_ids.get_mut());
            for (ix, stamp) in desired.iter().enumerate() {
                if dirty_ids.iter().any(|id| {
                    stamp.owns_entry(id) || stamp.identity == *id || stamp.identity.ends_with(id)
                }) {
                    self.list.remeasure_items(ix..ix + 1);
                }
            }
        }
        self.dirty_ids.get_mut().clear();
        self.remeasure_all = false;
        self.dirty.set(false);
        self.committed = desired;

        debug_assert_eq!(
            self.list.item_count(),
            self.committed.len(),
            "committed RowStamps must match ListState item_count"
        );

        if follow_end {
            *self.pending_nav.get_mut() = None;
            return CommitOutcome {
                negative_anchor: None,
                follow_end: true,
            };
        }

        // 1. Explicit one-shot navigation destination.
        if let Some(nav) = self.pending_nav.get_mut().take() {
            let negative_anchor = self.apply_pending_nav(nav);
            return CommitOutcome {
                negative_anchor,
                follow_end: false,
            };
        }

        // 2. Anchored mode without an explicit destination:
        //    If the painted top item was a real row whose identity survived at GPUI's updated
        //    anchor index, `splice` / `remeasure_items` already kept the exact pixel offset —
        //    issue ZERO `scroll_to` calls.
        let post_top = self.list.logical_scroll_top();
        let anchor_preserved = !did_reset
            && pre_top_stamp.as_ref().is_some_and(|before| {
                before.anchor_entry_id.is_some()
                    && self
                        .committed
                        .get(post_top.item_ix)
                        .is_some_and(|after| after.identity == before.identity)
            });

        if anchor_preserved {
            return CommitOutcome {
                negative_anchor: None,
                follow_end: false,
            };
        }

        // Otherwise (top was a synthetic row like `LoadEarlier`, or the top item was replaced /
        // removed), restore the captured reading position once.
        let negative_anchor = pre_position.and_then(|pos| self.apply_reading_position(&pos));
        CommitOutcome {
            negative_anchor,
            follow_end: false,
        }
    }

    fn apply_pending_nav(&self, nav: PendingNav) -> Option<(ListState, usize, Pixels)> {
        match nav {
            PendingNav::Restore(pos) => self.apply_reading_position(&pos),
            PendingNav::Entry(entry_id) => {
                if let Some(ix) = self
                    .committed
                    .iter()
                    .position(|stamp| stamp.owns_entry(&entry_id))
                {
                    self.list.scroll_to(ListOffset {
                        item_ix: ix,
                        offset_in_item: px(0.0),
                    });
                }
                None
            }
            #[cfg(test)]
            PendingNav::RawOffset(offset) => {
                self.list.scroll_to(offset);
                None
            }
        }
    }

    fn apply_reading_position(&self, pos: &ReadingPosition) -> Option<(ListState, usize, Pixels)> {
        let ix = self
            .committed
            .iter()
            .position(|stamp| stamp.owns_entry(&pos.item))?;
        if pos.offset < px(0.0) {
            self.list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.0),
            });
            Some((self.list.clone(), ix, -pos.offset))
        } else {
            self.list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: pos.offset,
            });
            None
        }
    }

    /// Reconciles `self.committed` → `desired` in `self.list`, preserving measured heights for all
    /// surviving identical rows (prefix, suffix, AND a surviving contiguous middle when both head
    /// and tail change simultaneously).
    fn reconcile_stamps(&self, desired: &[RowStamp], end_height_changed: bool) {
        let old = &self.committed;
        let old_len = old.len();
        let new_len = desired.len();

        // 1. Common identity prefix.
        let mut prefix = 0;
        while prefix < old_len
            && prefix < new_len
            && old[prefix].identity == desired[prefix].identity
        {
            prefix += 1;
        }

        // 2. Common identity suffix (disjoint from prefix).
        let mut suffix = 0;
        while suffix < old_len - prefix
            && suffix < new_len - prefix
            && old[old_len - 1 - suffix].identity == desired[new_len - 1 - suffix].identity
        {
            suffix += 1;
        }

        let old_mid_end = old_len - suffix;
        let new_mid_end = new_len - suffix;

        // Track `(old_idx, new_idx)` pairs of surviving rows so we remeasure only those whose
        // layout key changed.
        let mut survived: Vec<(usize, usize)> = Vec::with_capacity(new_len);
        for i in 0..prefix {
            survived.push((i, i));
        }

        if prefix < old_mid_end || prefix < new_mid_end {
            // Check if a contiguous middle block survived (e.g. simultaneous history prepend/evict
            // at the top AND live-tail update at the bottom).
            if let Some((old_run, new_run)) =
                longest_common_identity_run(old, desired, prefix..old_mid_end, prefix..new_mid_end)
            {
                // Splice higher range (tail of middle) first so lower indices remain valid.
                if old_run.end < old_mid_end || new_run.end < new_mid_end {
                    self.list
                        .splice(old_run.end..old_mid_end, new_mid_end - new_run.end);
                }
                // Then splice lower range (head of middle).
                if prefix < old_run.start || prefix < new_run.start {
                    self.list
                        .splice(prefix..old_run.start, new_run.start - prefix);
                }
                for (o, n) in old_run.zip(new_run) {
                    survived.push((o, n));
                }
            } else {
                self.list.splice(prefix..old_mid_end, new_mid_end - prefix);
            }
        }

        for k in 0..suffix {
            survived.push((old_mid_end + k, new_mid_end + k));
        }

        // Remeasure surviving rows whose layout key changed (or `EndSpacer` when composer height
        // changed), batched into contiguous ranges.
        let mut dirty_start: Option<usize> = None;
        let mut dirty_end: usize = 0;
        for (old_ix, new_ix) in survived {
            let changed = old[old_ix].layout_key != desired[new_ix].layout_key
                || (end_height_changed && desired[new_ix].is_end_spacer);
            if changed {
                match dirty_start {
                    Some(_) if dirty_end == new_ix => dirty_end = new_ix + 1,
                    Some(start) => {
                        self.list.remeasure_items(start..dirty_end);
                        dirty_start = Some(new_ix);
                        dirty_end = new_ix + 1;
                    }
                    None => {
                        dirty_start = Some(new_ix);
                        dirty_end = new_ix + 1;
                    }
                }
            }
        }
        if let Some(start) = dirty_start {
            self.list.remeasure_items(start..dirty_end);
        }
    }
}

/// Finds the longest contiguous matching identity run inside `old[old_range]` and `new[new_range]`.
/// Returns `None` if no matching run exists.
fn longest_common_identity_run(
    old: &[RowStamp],
    new: &[RowStamp],
    old_range: Range<usize>,
    new_range: Range<usize>,
) -> Option<(Range<usize>, Range<usize>)> {
    if old_range.is_empty() || new_range.is_empty() {
        return None;
    }
    let mut old_by_id: HashMap<&str, usize> = HashMap::with_capacity(old_range.len());
    for ix in old_range.clone() {
        old_by_id.entry(old[ix].identity.as_str()).or_insert(ix);
    }

    let mut best: Option<(Range<usize>, Range<usize>)> = None;
    let mut n = new_range.start;
    while n < new_range.end {
        if let Some(&o_start) = old_by_id.get(new[n].identity.as_str()) {
            let mut len = 1;
            while o_start + len < old_range.end
                && n + len < new_range.end
                && old[o_start + len].identity == new[n + len].identity
            {
                len += 1;
            }
            let replace = best.as_ref().is_none_or(|(best_o, _)| len > best_o.len());
            if replace {
                best = Some((o_start..o_start + len, n..n + len));
            }
            n += len;
        } else {
            n += 1;
        }
    }
    best
}
