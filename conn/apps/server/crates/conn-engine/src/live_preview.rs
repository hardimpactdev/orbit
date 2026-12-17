//! Bounded, in-memory live text preview hub for opt-in `orchestration.subscribeThread`
//! subscribers (`acceptLivePreviews: true`).
//!
//! Modeled on [`crate::output::CommandOutputHub`]: purely ephemeral, strictly byte-capped,
//! never written to SQLite, and never advancing any durable sequence cursor.
//!
//! Durable commits (`AssistantStreaming` -> `engine.sqlite`) remain unchanged alongside this hub.
//! Legacy clients see byte-identical durable streams; opt-in clients receive low-latency
//! `livePreview` (`replace` / `append` / `clear`) frames and drop their overlay whenever the
//! authoritative durable item settles or a reconnect/snapshot/rollback occurs.

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};

use serde_json::{Value, json};
use tokio::sync::watch;

use crate::lock;

/// Maximum number of threads with active live previews kept at once.
const MAX_LIVE_THREADS: usize = 16;
/// Maximum number of active live preview items per thread.
const MAX_ITEMS_PER_THREAD: usize = 8;
/// Maximum UTF-8 bytes held for a single streaming item preview. Items beyond this leave
/// the live preview lane and continue on the durable path.
const MAX_ITEM_BYTES: usize = 256 * 1024;
/// Global UTF-8 byte cap across all active items in the hub (~1 MiB).
const MAX_TOTAL_BYTES: usize = 1024 * 1024;

/// Per-subscriber delivery cursor: `item_id -> (epoch, delivered_utf8_bytes)`.
pub(crate) type PreviewCursor = HashMap<String, (u64, usize)>;

struct LiveItem {
    thread_id: String,
    item_id: String,
    run_id: Option<String>,
    item_type: String,
    ordinal: Option<i64>,
    /// Canonical item shell (with empty `text`) so `replace` frames are self-contained.
    item_shell: Value,
    /// Monotonic counter bumped on creation, reopen, or non-prefix rewrite.
    epoch: u64,
    text: String,
}

#[derive(Default)]
struct State {
    items: VecDeque<LiveItem>,
    total_bytes: usize,
    next_epoch: u64,
}

/// Bounded in-memory hub of live streaming assistant/reasoning text previews.
pub(crate) struct LivePreviewHub {
    state: Mutex<State>,
    changed: watch::Sender<u64>,
}

impl Default for LivePreviewHub {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::default()),
            changed: watch::Sender::new(0),
        }
    }
}

impl LivePreviewHub {
    /// Subscribes to hub changes. Must be called before the initial durable SQLite read
    /// so no preview update can be missed between snapshot and live streaming.
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn bump(&self) {
        let next = self.changed.borrow().wrapping_add(1);
        let _ = self.changed.send(next);
    }

    /// Publishes the latest streaming snapshot of one assistant/reasoning item.
    ///
    /// If the text exceeds [`MAX_ITEM_BYTES`], the item is retired from the live lane
    /// so subscribers drop their preview and continue smoothly on durable events.
    #[expect(
        clippy::too_many_arguments,
        reason = "each argument is a distinct canonical field of a live preview item"
    )]
    pub(crate) fn update(
        &self,
        thread_id: &str,
        item_id: &str,
        run_id: Option<String>,
        item_type: &str,
        ordinal: Option<i64>,
        item_shell: Value,
        text: &str,
    ) {
        if item_id.is_empty() || text.is_empty() {
            return;
        }
        if text.len() > MAX_ITEM_BYTES {
            self.retire_item(thread_id, item_id);
            return;
        }

        let mut changed = false;
        {
            let mut state = lock(&self.state);
            if let Some(pos) = state
                .items
                .iter()
                .position(|i| i.thread_id == thread_id && i.item_id == item_id)
            {
                if let Some(mut entry) = state.items.remove(pos) {
                    let old_len = entry.text.len();
                    state.total_bytes = state.total_bytes.saturating_sub(old_len);
                    if entry.text == text
                        && entry.item_type == item_type
                        && (ordinal.is_none() || entry.ordinal == ordinal)
                    {
                        state.total_bytes = state.total_bytes.saturating_add(old_len);
                        state.items.push_back(entry);
                        return;
                    }
                    // Evict oldest items from other threads (or oldest overall) to stay within MAX_TOTAL_BYTES.
                    evict_for_bytes(&mut state, thread_id, text.len());
                    if state.total_bytes.saturating_add(text.len()) > MAX_TOTAL_BYTES {
                        // Cannot fit even after eviction: retire this item gracefully.
                        changed = true;
                    } else {
                        let is_pure_extension =
                            entry.item_type == item_type && text.starts_with(&entry.text);
                        if !is_pure_extension {
                            state.next_epoch = state.next_epoch.wrapping_add(1).max(1);
                            entry.epoch = state.next_epoch;
                            entry.item_type = item_type.to_owned();
                            entry.item_shell = item_shell;
                        }
                        if entry.ordinal.is_none() {
                            entry.ordinal = ordinal;
                        }
                        if run_id.is_some() {
                            entry.run_id = run_id;
                        }
                        entry.text.clear();
                        entry.text.push_str(text);
                        state.total_bytes = state.total_bytes.saturating_add(entry.text.len());
                        state.items.push_back(entry);
                        changed = true;
                    }
                }
            } else {
                // Enforce per-thread item cap.
                let thread_count = state
                    .items
                    .iter()
                    .filter(|i| i.thread_id == thread_id)
                    .count();
                if thread_count >= MAX_ITEMS_PER_THREAD
                    && let Some(pos) = state.items.iter().position(|i| i.thread_id == thread_id)
                    && let Some(evicted) = state.items.remove(pos)
                {
                    state.total_bytes = state.total_bytes.saturating_sub(evicted.text.len());
                }

                // Enforce distinct thread cap.
                enforce_thread_cap(&mut state, thread_id);
                // Enforce global byte cap.
                evict_for_bytes(&mut state, thread_id, text.len());

                if state.total_bytes.saturating_add(text.len()) <= MAX_TOTAL_BYTES {
                    state.next_epoch = state.next_epoch.wrapping_add(1).max(1);
                    let epoch = state.next_epoch;
                    state.total_bytes = state.total_bytes.saturating_add(text.len());
                    state.items.push_back(LiveItem {
                        thread_id: thread_id.to_owned(),
                        item_id: item_id.to_owned(),
                        run_id,
                        item_type: item_type.to_owned(),
                        ordinal,
                        item_shell,
                        epoch,
                        text: text.to_owned(),
                    });
                    changed = true;
                }
            }
        }
        if changed {
            self.bump();
        }
    }

    /// Retires one item (e.g. when its settled `streaming: false` event commits).
    pub(crate) fn retire_item(&self, thread_id: &str, item_id: &str) {
        let removed = {
            let mut state = lock(&self.state);
            if let Some(pos) = state
                .items
                .iter()
                .position(|i| i.thread_id == thread_id && i.item_id == item_id)
            {
                if let Some(evicted) = state.items.remove(pos) {
                    state.total_bytes = state.total_bytes.saturating_sub(evicted.text.len());
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if removed {
            self.bump();
        }
    }

    /// Retires every live preview belonging to `thread_id` (run end, rollback, or session close).
    pub(crate) fn retire_thread(&self, thread_id: &str) {
        let removed = {
            let mut state = lock(&self.state);
            let before = state.items.len();
            let mut freed: usize = 0;
            state.items.retain(|item| {
                if item.thread_id == thread_id {
                    freed = freed.saturating_add(item.text.len());
                    false
                } else {
                    true
                }
            });
            state.total_bytes = state.total_bytes.saturating_sub(freed);
            state.items.len() != before
        };
        if removed {
            self.bump();
        }
    }

    /// Computes the next minimal set of `livePreview` frames (`replace`, `append`, `clear`)
    /// for one subscriber on `thread_id`, updating `cursor` in place.
    pub(crate) fn frames_for(&self, thread_id: &str, cursor: &mut PreviewCursor) -> Vec<Value> {
        let state = lock(&self.state);
        let mut out = Vec::new();
        let mut seen = Vec::new();

        for item in state.items.iter().filter(|i| i.thread_id == thread_id) {
            seen.push(item.item_id.clone());
            match cursor.get(&item.item_id).copied() {
                Some((epoch, sent)) if epoch == item.epoch && sent == item.text.len() => {
                    // Already up to date.
                }
                Some((epoch, sent))
                    if epoch == item.epoch
                        && sent < item.text.len()
                        && item.text.is_char_boundary(sent) =>
                {
                    let delta = &item.text[sent..];
                    let mut frame = json!({
                        "kind": "livePreview",
                        "action": "append",
                        "itemId": item.item_id,
                        "itemType": item.item_type,
                        "epoch": item.epoch,
                        "offset": sent,
                        "delta": delta,
                    });
                    if let Some(run_id) = &item.run_id {
                        frame["runId"] = json!(run_id);
                    }
                    out.push(frame);
                    cursor.insert(item.item_id.clone(), (item.epoch, item.text.len()));
                }
                _ => {
                    let mut frame = json!({
                        "kind": "livePreview",
                        "action": "replace",
                        "itemId": item.item_id,
                        "itemType": item.item_type,
                        "epoch": item.epoch,
                        "item": item.item_shell,
                        "text": item.text,
                    });
                    if let Some(run_id) = &item.run_id {
                        frame["runId"] = json!(run_id);
                    }
                    if let Some(ordinal) = item.ordinal {
                        frame["ordinal"] = json!(ordinal);
                    }
                    out.push(frame);
                    cursor.insert(item.item_id.clone(), (item.epoch, item.text.len()));
                }
            }
        }

        // Emit explicit `clear` for any previously delivered item that retired from the hub.
        let stale: Vec<(String, u64)> = cursor
            .iter()
            .filter(|(id, _)| !seen.iter().any(|s| s == *id))
            .map(|(id, (epoch, _))| (id.clone(), *epoch))
            .collect();
        for (id, epoch) in stale {
            cursor.remove(&id);
            out.push(json!({
                "kind": "livePreview",
                "action": "clear",
                "itemId": id,
                "epoch": epoch,
            }));
        }

        out
    }
}

fn enforce_thread_cap(state: &mut State, incoming_thread: &str) {
    let mut threads: Vec<&str> = Vec::new();
    for item in &state.items {
        if item.thread_id == incoming_thread {
            return;
        }
        if !threads.contains(&item.thread_id.as_str()) {
            threads.push(item.thread_id.as_str());
        }
    }
    if threads.len() < MAX_LIVE_THREADS {
        return;
    }
    if let Some(oldest_thread) = threads.first().map(|s| (*s).to_owned()) {
        let mut freed: usize = 0;
        state.items.retain(|item| {
            if item.thread_id == oldest_thread {
                freed = freed.saturating_add(item.text.len());
                false
            } else {
                true
            }
        });
        state.total_bytes = state.total_bytes.saturating_sub(freed);
    }
}

fn evict_for_bytes(state: &mut State, prefer_keep_thread: &str, needed: usize) {
    while state.total_bytes.saturating_add(needed) > MAX_TOTAL_BYTES {
        let victim = state
            .items
            .iter()
            .position(|i| i.thread_id != prefer_keep_thread)
            .or_else(|| (!state.items.is_empty()).then_some(0));
        let Some(pos) = victim else {
            break;
        };
        if let Some(evicted) = state.items.remove(pos) {
            state.total_bytes = state.total_bytes.saturating_sub(evicted.text.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_replace_then_append_then_clear() {
        let hub = LivePreviewHub::default();
        let mut cursor = PreviewCursor::new();

        hub.update(
            "t1",
            "item-1",
            Some("run-1".to_owned()),
            "assistant_message",
            Some(3),
            json!({"id": "item-1", "type": "assistant_message", "text": ""}),
            "Hello",
        );
        let frames = hub.frames_for("t1", &mut cursor);
        assert_eq!(frames.len(), 1, "first update emits replace");
        assert_eq!(frames[0]["action"], "replace");
        assert_eq!(frames[0]["text"], "Hello");
        assert_eq!(frames[0]["ordinal"], 3);
        let epoch = frames[0]["epoch"].as_u64().expect("epoch");

        hub.update(
            "t1",
            "item-1",
            Some("run-1".to_owned()),
            "assistant_message",
            Some(3),
            json!({"id": "item-1", "type": "assistant_message", "text": ""}),
            "Hello world",
        );
        let frames = hub.frames_for("t1", &mut cursor);
        assert_eq!(frames.len(), 1, "extension emits append");
        assert_eq!(frames[0]["action"], "append");
        assert_eq!(frames[0]["epoch"], epoch);
        assert_eq!(frames[0]["offset"], 5);
        assert_eq!(frames[0]["delta"], " world");

        // No-op poll emits nothing.
        assert!(hub.frames_for("t1", &mut cursor).is_empty());

        hub.retire_item("t1", "item-1");
        let frames = hub.frames_for("t1", &mut cursor);
        assert_eq!(frames.len(), 1, "retire emits clear");
        assert_eq!(frames[0]["action"], "clear");
        assert_eq!(frames[0]["itemId"], "item-1");
        assert_eq!(frames[0]["epoch"], epoch);
    }

    #[test]
    fn non_prefix_rewrite_bumps_epoch_and_replaces() {
        let hub = LivePreviewHub::default();
        let mut cursor = PreviewCursor::new();

        hub.update(
            "t1",
            "i1",
            None,
            "assistant_message",
            None,
            json!({}),
            "Hello world",
        );
        let first = hub.frames_for("t1", &mut cursor);
        let e1 = first[0]["epoch"].as_u64().expect("epoch");

        hub.update(
            "t1",
            "i1",
            None,
            "assistant_message",
            None,
            json!({}),
            "Revised text",
        );
        let second = hub.frames_for("t1", &mut cursor);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0]["action"], "replace");
        assert_eq!(second[0]["text"], "Revised text");
        assert!(second[0]["epoch"].as_u64().expect("epoch") > e1);
    }

    #[test]
    fn oversized_item_retires_cleanly() {
        let hub = LivePreviewHub::default();
        let mut cursor = PreviewCursor::new();

        hub.update(
            "t1",
            "i1",
            None,
            "assistant_message",
            None,
            json!({}),
            "small",
        );
        assert_eq!(hub.frames_for("t1", &mut cursor).len(), 1);

        let huge = "x".repeat(MAX_ITEM_BYTES + 1);
        hub.update(
            "t1",
            "i1",
            None,
            "assistant_message",
            None,
            json!({}),
            &huge,
        );
        let cleared = hub.frames_for("t1", &mut cursor);
        assert_eq!(cleared.len(), 1);
        assert_eq!(cleared[0]["action"], "clear");
    }

    #[test]
    fn late_subscriber_catches_up_with_single_replace() {
        let hub = LivePreviewHub::default();
        let mut fast = PreviewCursor::new();
        let mut late = PreviewCursor::new();

        hub.update(
            "t1",
            "i1",
            None,
            "assistant_message",
            Some(1),
            json!({}),
            "Part 1",
        );
        let _ = hub.frames_for("t1", &mut fast);
        hub.update(
            "t1",
            "i1",
            None,
            "assistant_message",
            Some(1),
            json!({}),
            "Part 1 + Part 2",
        );

        let fast_frames = hub.frames_for("t1", &mut fast);
        assert_eq!(fast_frames[0]["action"], "append");
        assert_eq!(fast_frames[0]["delta"], " + Part 2");

        let late_frames = hub.frames_for("t1", &mut late);
        assert_eq!(late_frames[0]["action"], "replace");
        assert_eq!(late_frames[0]["text"], "Part 1 + Part 2");
        assert_eq!(late_frames[0]["ordinal"], 1);
    }
}
