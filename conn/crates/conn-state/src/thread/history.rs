//! Pagination boundaries belong to the rows, not their current vector indices.
use super::{
    Checkpoint, ConversationMessage, HashSet, Run, ThreadState, TimelineEntry,
    is_tracked_run_working,
};
use conn_contract::OrchestrationV2ThreadHistoryPage as Page;

/// Keep the visible page and a neighbor on either side. Live events arrive
/// individually, so group them by the device cache's maximum page size.
const PAGES: usize = 3;
const LIVE_PAGE: usize = 75;
/// Largest bounded server snapshot, including a long tool-heavy turn.
const SNAPSHOT_ROWS: usize = 500;

#[derive(Clone, Debug)]
struct Boundary {
    first: String,
    older: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct History {
    starts: Vec<Boundary>,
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

    /// First entry id of the newest loaded page that prepending an older page would evict,
    /// or `None` while fewer than [`PAGES`] pages are retained in memory.
    #[must_use]
    pub fn older_prepend_evict_start(&self) -> Option<&str> {
        (self.history.starts.len() >= PAGES)
            .then(|| self.history.starts.last().map(|start| start.first.as_str()))
            .flatten()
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

    /// Adds one page before the window, returning the number inserted before eviction.
    pub fn prepend_history_page(&mut self, page: Page) -> usize {
        self.merge_history(page, Direction::Older)
    }

    /// Adds one page after the window, returning the number inserted before eviction.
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
    /// keeps the original rows, but the live reducer only retains the tail.
    pub(super) fn bound_snapshot(&mut self, more: bool) {
        self.has_more_history = more;
        if self.entries.len() > SNAPSHOT_ROWS {
            self.entries.drain(..self.entries.len() - SNAPSHOT_ROWS);
            self.history_cursor = None;
            self.has_more_history = true;
            self.history.starts.clear();
            self.note_first_page();
            self.prune_entries();
        }
    }

    pub(super) fn note_first_page(&mut self) {
        if let Some(first) = self.entries.first() {
            self.history.starts.insert(
                0,
                Boundary {
                    first: first.id().to_owned(),
                    older: self.history_cursor.clone(),
                },
            );
        }
    }

    pub(super) fn finish_page(
        &mut self,
        direction: Direction,
        count: usize,
        cursor: Option<String>,
        older: bool,
        newer: bool,
    ) {
        self.loading_earlier = false;
        self.loading_newer = false;
        if direction != Direction::Older {
            self.has_newer_history = newer;
        }
        if direction == Direction::Newer {
            if count > 0 {
                self.history.starts.push(Boundary {
                    first: self.entries[self.entries.len() - count].id().to_owned(),
                    older: cursor,
                });
            }
        } else {
            self.history_cursor = cursor;
            self.has_more_history = older;
            if count > 0 {
                self.note_first_page();
            }
        }
        if self.has_newer_history {
            self.entries
                .retain(|e| !matches!(e, TimelineEntry::QueuedUser { .. }));
        } else {
            self.reconcile_queued_runs(true);
        }
        self.trim_pages(direction);
        self.prune_entries();
    }

    fn trim_pages(&mut self, direction: Direction) {
        while self.history.starts.len() > PAGES {
            if direction == Direction::Older {
                let Some(last) = self.history.starts.last() else {
                    break;
                };
                let Some(index) = self.entries.iter().position(|e| e.id() == last.first) else {
                    self.history.starts.pop();
                    continue;
                };
                // Never evict the page containing the reader's active viewport anchor (or any item
                // at/after it), which would yank the reader's scroll position out from under them
                // and trigger a destructive seek back to the tail.
                if let Some(anchor) = self.history.anchor.as_deref()
                    && self.entries[index..].iter().any(|e| e.id() == anchor)
                {
                    break;
                }
                self.history.starts.pop();
                self.entries.truncate(index);
                self.history.after = None;
                self.has_newer_history = true;
            } else {
                let Some(second) = self.history.starts.get(1) else {
                    break;
                };
                let Some(index) = self.entries.iter().position(|e| e.id() == second.first) else {
                    self.history.starts.remove(0);
                    continue;
                };
                if let Some(anchor) = self.history.anchor.as_deref()
                    && self.entries[..index].iter().any(|e| e.id() == anchor)
                {
                    break;
                }
                self.history.starts.remove(0);
                let first = &self.history.starts[0];
                self.entries.drain(..index);
                self.history.before = None;
                self.history_cursor.clone_from(&first.older);
                self.has_more_history = true;
            }
        }
    }

    /// Never append a tail event across a gap, or put a late edit to an evicted
    /// row at the front. The database still receives the event.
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

    pub(super) fn bound_live(&mut self, before: usize) {
        self.history.events += 1;
        if self.history.events >= LIVE_PAGE {
            self.prune_entries();
        }
        if self.has_newer_history
            || self.loading_earlier
            || self.entries.len() <= before
            || self.entries.len() <= PAGES * LIVE_PAGE
        {
            return;
        }
        // A server page can itself exceed 75 rows. Only split off newly
        // accumulated live rows once the current page is full.
        let last = self
            .history
            .starts
            .last()
            .and_then(|start| self.entries.iter().position(|e| e.id() == start.first))
            .unwrap_or(0);
        if self.entries.len() <= last + LIVE_PAGE {
            return;
        }
        if let Some(anchor) = self.history.anchor.as_deref()
            && self.entries[..LIVE_PAGE].iter().any(|e| e.id() == anchor)
        {
            self.entries.truncate(before);
            self.entries
                .retain(|entry| !matches!(entry, TimelineEntry::QueuedUser { .. }));
            self.has_newer_history = true;
        } else {
            self.entries.drain(..LIVE_PAGE);
            self.history.before = None;
            self.history.starts.clear();
            // The older cursor belonged to the evicted edge. The engine
            // resolves this new edge by stable id on the device.
            self.history_cursor = None;
            self.has_more_history = true;
            self.note_first_page();
        }
        self.prune_entries();
    }

    pub(super) fn prune_entries(&mut self) {
        self.history.events = 0;
        let ids: HashSet<_> = self.entries.iter().map(TimelineEntry::id).collect();
        self.history
            .starts
            .retain(|start| ids.contains(start.first.as_str()));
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
mod bound_live_tests {
    use super::*;

    #[test]
    fn bound_live_preserves_older_edge_while_loading_earlier() {
        let mut state = ThreadState::new("t-1".to_owned());
        for i in 0..(PAGES * LIVE_PAGE + 10) {
            state.entries.push(TimelineEntry::User {
                id: format!("item-{i}"),
                text: format!("msg {i}"),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                is_steer: false,
                review_comments: Vec::new(),
                run_id: None,
            });
        }
        let before_edge = state.older_item_id().map(str::to_owned);
        state.loading_earlier = true;
        let before_len = state.entries.len() - 1;
        state.bound_live(before_len);
        assert_eq!(
            state.older_item_id(),
            before_edge.as_deref(),
            "bound_live must not drain oldest entries while Read::Older is in flight"
        );
    }
}
