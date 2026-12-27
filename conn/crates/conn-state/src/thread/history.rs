//! Pagination boundaries belong to the rows, not their current vector indices.
//!
//! Loaded history pages stay in memory for the lifetime of the open thread: scrolling up prepends
//! older pages without evicting already-loaded newer messages, so scrolling back down never
//! re-fetches or invalidates measured list heights.
use super::{
    Checkpoint, ConversationMessage, HashSet, Run, ThreadState, TimelineEntry,
    is_tracked_run_working,
};
use conn_contract::OrchestrationV2ThreadHistoryPage as Page;

/// How often live events trigger auxiliary metadata housekeeping in [`ThreadState::prune_entries`].
const LIVE_PAGE: usize = 75;
/// Largest bounded server snapshot, including a long tool-heavy turn.
const SNAPSHOT_ROWS: usize = 500;

#[derive(Clone, Debug, Default)]
pub(super) struct History {
    anchor: Option<String>,
    events: usize,
    // Checkpoints and unknown wire rows need not produce a timeline entry.
    // Even an entirely filtered page must advance the device read boundary.
    pub(super) before: Option<String>,
    pub(super) after: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Older,
    Newer,
    Replace,
}

impl ThreadState {
    /// Pins the reader's visible item during live updates. Clear when following the tail.
    pub fn set_history_anchor(&mut self, item_id: Option<&str>) {
        if self.history.anchor.as_deref() != item_id {
            self.history.anchor = item_id.map(str::to_owned);
        }
    }

    /// The exclusive older boundary on the device, including filtered pages.
    #[must_use]
    pub fn older_item_id(&self) -> Option<&str> {
        self.history
            .before
            .as_deref()
            .or_else(|| self.entries.first().map(TimelineEntry::id))
    }

    /// The exclusive newer boundary, excluding synthetic queued messages.
    #[must_use]
    pub fn newer_item_id(&self) -> Option<&str> {
        if let Some(after) = &self.history.after {
            return Some(after);
        }
        self.entries
            .iter()
            .rev()
            .find(|e| !matches!(e, TimelineEntry::QueuedUser { .. }))
            .map(TimelineEntry::id)
    }

    /// Fill gaps in the control records before merging a device page. A newer
    /// stream update already in memory wins over the copy read from disk.
    pub fn restore_history_controls(
        &mut self,
        runs: &[Run],
        checkpoints: &[Checkpoint],
        messages: &[ConversationMessage],
    ) {
        self.queue_settled = None;
        for run in runs {
            if !self.runs.contains_key(&run.id) {
                self.record_run(run);
                self.record_run_timing(run);
            }
        }
        for checkpoint in checkpoints {
            if checkpoint
                .run_id
                .as_ref()
                .is_some_and(|id| !self.turn_checkpoints.contains_key(id))
            {
                self.record_checkpoint(checkpoint);
            }
        }
        for message in messages {
            if !self.messages.contains_key(&message.id) {
                self.record_message(message);
            }
        }
    }

    /// Adds one page before the loaded history, returning the number of inserted rows.
    /// Already-loaded newer messages remain in memory.
    pub fn prepend_history_page(&mut self, page: Page) -> usize {
        self.merge_history(page, Direction::Older)
    }

    /// Adds one page after the loaded history (following a disconnected seek), returning the
    /// number of inserted rows. Already-loaded older messages remain in memory.
    pub fn append_history_page(&mut self, page: Page) -> usize {
        self.merge_history(page, Direction::Newer)
    }

    /// Moves to a disconnected window without changing the subscription or its resume sequence.
    pub fn replace_history_page(&mut self, page: Page) -> usize {
        self.entries.clear();
        self.history = History::default();
        // Clear row details now, but prune run-level metadata only once
        // the replacement rows identify the runs that are still in view.
        self.clear_entry_details();
        self.merge_history(page, Direction::Replace)
    }

    pub(super) fn clear_entry_details(&mut self) {
        self.ordinals.clear();
        self.places.clear();
        self.entry_timings.clear();
        self.approval_details.clear();
        self.approval_requests.clear();
        self.feed_details.clear();
        self.subagent_of_entry.clear();
    }

    /// Older servers can ignore the bounded snapshot capability. The device
    /// keeps the original rows, but the live reducer only retains the tail on initial open.
    pub(super) fn bound_snapshot(&mut self, more: bool) {
        self.has_more_history = more;
        if self.entries.len() > SNAPSHOT_ROWS {
            self.entries.drain(..self.entries.len() - SNAPSHOT_ROWS);
            self.history_cursor = None;
            self.has_more_history = true;
            self.prune_entries();
        }
    }

    pub(super) fn finish_page(
        &mut self,
        direction: Direction,
        _count: usize,
        cursor: Option<String>,
        older: bool,
        newer: bool,
    ) {
        self.loading_earlier = false;
        self.loading_newer = false;
        if direction != Direction::Older {
            self.has_newer_history = newer;
        }
        if direction != Direction::Newer {
            self.history_cursor = cursor;
            self.has_more_history = older;
        }
        if self.has_newer_history {
            self.entries
                .retain(|e| !matches!(e, TimelineEntry::QueuedUser { .. }));
        } else {
            self.reconcile_queued_runs(true);
        }
        self.prune_entries();
    }

    /// Never append a tail event across a gap, or put a late edit to an unloaded
    /// older row at the front. The database still receives the event.
    pub(super) fn outside_window(&self, id: &str, ordinal: i64) -> bool {
        if self.ordinals.contains_key(id) {
            return false;
        }
        self.has_newer_history
            || (self.has_more_history
                && self
                    .entries
                    .first()
                    .and_then(|e| self.ordinals.get(e.id()))
                    .is_some_and(|first| ordinal < *first))
    }

    /// Periodically prunes orphaned metadata maps during live streaming without ever evicting
    /// loaded timeline rows.
    pub(super) fn bound_live(&mut self, _before: usize) {
        self.history.events += 1;
        if self.history.events >= LIVE_PAGE {
            self.prune_entries();
        }
    }

    pub(super) fn prune_entries(&mut self) {
        self.history.events = 0;
        crate::visits::entries(self.entries.len());
        let ids: HashSet<_> = self.entries.iter().map(TimelineEntry::id).collect();
        self.ordinals.retain(|id, _| ids.contains(id.as_str()));
        self.places.retain(|id, _| ids.contains(id.as_str()));
        self.entry_timings.retain(|id, _| ids.contains(id.as_str()));
        self.approval_details
            .retain(|id, _| ids.contains(id.as_str()));
        self.approval_requests
            .retain(|id, _| ids.contains(id.as_str()));
        self.feed_details.retain(|id, _| ids.contains(id.as_str()));
        self.subagent_of_entry
            .retain(|id, _| ids.contains(id.as_str()));
        let agents: HashSet<_> = self.subagent_of_entry.values().collect();
        let runs: HashSet<_> = self
            .entry_timings
            .values()
            .filter_map(|timing| timing.run_id.as_deref())
            .collect();
        self.subagents.retain(|id, sub| {
            sub.live()
                || agents.contains(id)
                || sub.run_id.as_deref().is_some_and(|run| runs.contains(run))
        });
        self.subagent_models
            .retain(|id, _| self.subagents.contains_key(id));
        let latest = self.runs.values().map(|run| run.ordinal).max();
        self.runs.retain(|id, run| {
            runs.contains(id.as_str())
                || is_tracked_run_working(run)
                || run.status == super::RunStatus::Queued
                || Some(run.ordinal) == latest
        });
        self.run_timings
            .retain(|id, _| runs.contains(id.as_str()) || self.runs.contains_key(id));
        self.turn_checkpoints
            .retain(|id, _| runs.contains(id.as_str()) || self.runs.contains_key(id));
        let messages: HashSet<_> = self.runs.values().map(|run| &run.user_message_id).collect();
        self.messages.retain(|id, _| {
            messages.contains(id) || ids.contains(format!("turn-item:{id}").as_str())
        });
        if self.provider_threads.len() > LIVE_PAGE {
            let mut latest: Vec<_> = self.provider_threads.values().collect();
            latest.sort_unstable_by_key(|provider| std::cmp::Reverse(&provider.updated_at));
            let keep: HashSet<_> = latest
                .into_iter()
                .take(LIVE_PAGE)
                .map(|p| p.id.clone())
                .collect();
            self.provider_threads.retain(|id, _| {
                keep.contains(id) || Some(id) == self.active_provider_thread_id.as_ref()
            });
        }
        self.provider_turns
            .drain(..self.provider_turns.len().saturating_sub(LIVE_PAGE));
        self.compactions
            .drain(..self.compactions.len().saturating_sub(LIVE_PAGE));
    }
}

#[cfg(test)]
mod history_retention_tests {
    use super::*;

    fn user_entry(i: usize) -> TimelineEntry {
        TimelineEntry::User {
            id: format!("item-{i}"),
            text: format!("msg {i}"),
            created_by_agent: false,
            sender: None,
            created_at: None,
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: None,
        }
    }

    #[test]
    fn bound_live_retains_all_loaded_entries_without_eviction() {
        let mut state = ThreadState::new("t-1".to_owned());
        let total = 4 * LIVE_PAGE + 10;
        for i in 0..total {
            state.entries.push(user_entry(i));
        }
        let before_edge = state.older_item_id().map(str::to_owned);
        state.set_history_anchor(Some("item-0"));
        for _ in 0..LIVE_PAGE {
            let before_len = state.entries.len() - 1;
            state.bound_live(before_len);
        }
        assert_eq!(
            state.entries.len(),
            total,
            "live events must never evict loaded rows"
        );
        assert!(
            !state.has_newer_history,
            "live events must never disconnect the tail"
        );
        assert_eq!(state.older_item_id(), before_edge.as_deref());
    }

    #[test]
    fn finish_page_never_evicts_older_or_newer_pages() {
        let mut state = ThreadState::new("t-1".to_owned());
        // Simulate 6 prepended older pages (way past the old 3-page eviction cap).
        for page in (0..6usize).rev() {
            let start = page * 10;
            let mut batch: Vec<_> = (start..start + 10).map(user_entry).collect();
            batch.append(&mut state.entries);
            state.entries = batch;
            state.finish_page(
                Direction::Older,
                10,
                (page > 0).then(|| format!("cur-{page}")),
                page > 0,
                false,
            );
        }
        assert_eq!(state.entries.len(), 60, "all 6 pages must remain loaded");
        assert!(!state.has_more_history);
        assert!(
            !state.has_newer_history,
            "scrolling upward must never evict newer pages or set has_newer_history"
        );
    }
}
