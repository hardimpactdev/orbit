//! One history read for the selected chat. Only the location survives leaving the thread.
//! The engine owns all cached pages and merges live traffic into the bounded window.

use std::collections::HashMap;

use conn_cache::{Engine, Window};
use conn_client::ClientError;
use conn_contract::OrchestrationV2ThreadHistoryPage;
use gpui_kit::{App, Context, px};

use super::ConnMacApp;
use crate::chat::{HistoryAction, ReadingPosition};
use crate::session_state::{SavedReadingPosition, sanitize_reading_positions};

type Key = (String, String);

/// How far (in points) a handed-over reading position may lie from the shown one and still be
/// the same place: layout rounding, not a scroll.
const RETURN_TOLERANCE_PX: f32 = 0.5;

/// A handover guest's history read that the window in memory already answered (`handover.log`).
fn note_history_in_memory(read: &Read) {
    if crate::handover::waiting() {
        crate::handover::note(format_args!(
            "history ms=0 read={} source=memory",
            read.label()
        ));
    }
}

/// Where `saved` (an update handover's GO) has the reader in the thread `key`.
fn handed_over_read(saved: &[SavedReadingPosition], key: &Key) -> Read {
    saved
        .iter()
        .find(|p| p.environment == key.0 && p.thread_id == key.1 && p.offset_px.is_finite())
        .map_or(Read::Latest, |p| {
            Read::Return(ReadingPosition {
                item: p.item.clone(),
                offset: px(p.offset_px),
            })
        })
}

#[derive(Default)]
pub(super) struct History {
    shown: Option<Key>,
    /// Where the reader left each thread, with when (`parked`), so a saved session keeps the
    /// newest ones.
    positions: HashMap<Key, (u64, ReadingPosition)>,
    parked: u64,
    /// Wait for the first device read or snapshot before attempting a return.
    destination: Option<Read>,
    flight: Option<Flight>,
    retry: Option<Read>,
    /// A plain connection gets its latest page from the next bounded snapshot.
    awaiting_snapshot: bool,
    /// Capture requests before dispatch when a test supplies the replies itself.
    #[cfg(test)]
    plain_requests: Option<Vec<PlainRequest>>,
    /// Older pages requested from an engine so far.
    #[cfg(test)]
    pub(super) older_reads: usize,
    /// Holds the next engine read's reply until the test sends.
    #[cfg(test)]
    pub(super) hold_next_read: Option<futures::channel::oneshot::Receiver<()>>,
}

struct Flight {
    ticket: u64,
    engine: Option<u64>,
    read: Read,
    /// When the read started, for a handover guest's `handover.log`.
    started: std::time::Instant,
}

#[derive(Clone)]
struct PlainRequest {
    key: Key,
    ticket: u64,
    generation: u64,
    boundary: String,
    before_item: bool,
}

#[derive(Clone, Debug)]
enum Read {
    Older,
    Newer,
    Return(ReadingPosition),
    Prompt(String),
    Latest,
}

impl Read {
    fn target(&self) -> Option<&str> {
        match self {
            Self::Prompt(id) => Some(id),
            Self::Return(position) => Some(&position.item),
            _ => None,
        }
    }

    fn edge(&self) -> bool {
        matches!(self, Self::Older | Self::Newer)
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Older => "older",
            Self::Newer => "newer",
            Self::Return(_) => "return",
            Self::Prompt(_) => "prompt",
            Self::Latest => "latest",
        }
    }

    fn plain_boundary<'a>(
        &'a self,
        thread: &'a conn_state::ThreadState,
        before_item: bool,
    ) -> Option<&'a str> {
        match self {
            Self::Older if before_item => thread.entries.first().map(conn_state::TimelineEntry::id),
            Self::Older => thread.history_cursor.as_deref(),
            Self::Newer => thread.newer_item_id(),
            _ => self.target(),
        }
    }

    fn finish(&self, engine: &mut Engine, id: &str, window: Option<Window>) -> bool {
        match self {
            Self::Older => {
                engine.finish_older(id, window) > 0
                    || engine.thread(id).is_some_and(|t| !t.has_more_history)
            }
            Self::Newer => {
                engine.finish_newer(id, window) > 0
                    || engine.thread(id).is_some_and(|t| !t.has_newer_history)
            }
            _ => engine.finish_seek(id, window),
        }
    }
}

impl ConnMacApp {
    /// Called before sync_open_threads closes the previous stream or set_thread resets its list.
    pub(in crate::app) fn prepare_history(&mut self, cx: &mut Context<'_, Self>) {
        let next = self
            .layout
            .selected_thread_id
            .as_ref()
            .filter(|_| self.draft.is_none())
            .map(|id| {
                (
                    self.thread_env(id).unwrap_or_default().to_owned(),
                    id.clone(),
                )
            });
        if self.threads.history.shown == next {
            self.reconcile_history(next.as_ref(), cx);
            return;
        }

        if let Some(key) = self.threads.history.shown.clone() {
            let position = self.shown_reading_position(cx);
            self.pin_history(&key, position.as_ref());
            let history = &mut self.threads.history;
            if let Some(position) = position {
                history.parked += 1;
                history.positions.insert(key, (history.parked, position));
            } else {
                history.positions.remove(&key);
            }
        }
        self.cancel_history();
        let history = &mut self.threads.history;
        history.retry = None;
        history.destination = next.as_ref().map(|key| {
            history
                .positions
                .remove(key)
                .map_or(Read::Latest, |(_, position)| Read::Return(position))
        });
        history.shown = next;
        self.chat
            .update(cx, |chat, cx| chat.history_error(false, cx));
    }

    /// Where the reader is in the shown thread, as leaving it would park it: `None` at the bottom.
    fn shown_reading_position(&self, cx: &App) -> Option<ReadingPosition> {
        let history = &self.threads.history;
        history.shown.as_ref()?;
        // A second switch before a seek finishes must not save the temporary tail.
        let returning = history
            .destination
            .as_ref()
            .or_else(|| history.flight.as_ref().map(|flight| &flight.read))
            .or(history
                .retry
                .as_ref()
                .filter(|read| matches!(read, Read::Return(_))));
        match returning {
            Some(Read::Return(position)) => Some(position.clone()),
            Some(Read::Latest) => None,
            _ if history.awaiting_snapshot => None,
            _ => self.chat.read(cx).reading_position(),
        }
    }

    /// The reading positions a session saves, newest first: the shown thread's live one, then the
    /// parked ones. The shown thread at the bottom saves none, so it reopens at the bottom.
    pub(in crate::app) fn saved_reading_positions(&self, cx: &App) -> Vec<SavedReadingPosition> {
        let history = &self.threads.history;
        let saved = |(env, id): &Key, position: &ReadingPosition| SavedReadingPosition {
            environment: env.clone(),
            thread_id: id.clone(),
            item: position.item.clone(),
            offset_px: f32::from(position.offset),
        };
        let shown = history.shown.as_ref().and_then(|key| {
            self.shown_reading_position(cx)
                .map(|position| saved(key, &position))
        });
        let mut parked: Vec<_> = history
            .positions
            .iter()
            .filter(|(key, _)| history.shown.as_ref() != Some(*key))
            .collect();
        parked.sort_by_key(|(_, (parked, _))| std::cmp::Reverse(*parked));
        sanitize_reading_positions(
            shown
                .into_iter()
                .chain(parked.into_iter().map(|(key, (_, p))| saved(key, p))),
        )
    }

    /// Whether the shown thread still waits for a history read (a jump or one in flight).
    pub(in crate::app) fn history_busy(&self) -> bool {
        self.threads.history.destination.is_some() || self.threads.history.flight.is_some()
    }

    /// Makes `saved` the only parked reading positions: a thread it leaves out opens at its
    /// latest messages.
    pub(in crate::app) fn replace_reading_positions(&mut self, saved: &[SavedReadingPosition]) {
        self.threads.history.positions.clear();
        self.seed_reading_positions(saved);
    }

    /// Moves the shown thread to where `saved` has its reader, or to its latest messages when
    /// `saved` has none for it: an update handover's last word on where the reader is.
    pub(in crate::app) fn return_shown_thread(
        &mut self,
        saved: &[SavedReadingPosition],
        cx: &mut Context<'_, Self>,
    ) {
        let Some(key) = self.threads.history.shown.clone() else {
            return;
        };
        let read = handed_over_read(saved, &key);
        self.threads.history.positions.remove(&key);
        self.cancel_history();
        self.threads.history.retry = None;
        self.chat
            .update(cx, |chat, cx| chat.history_error(false, cx));
        self.threads.history.destination = Some(read);
        self.restore_history(cx);
        self.sync_chat(cx);
    }

    /// [`Self::return_shown_thread`], unless the shown thread (in `environment`, when GO names
    /// one) already rests at, or is being read to, where `saved` has its reader: then its history
    /// read goes on. Returns whether it moved.
    pub(in crate::app) fn return_shown_thread_if_moved(
        &mut self,
        saved: &[SavedReadingPosition],
        environment: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(key) = self.threads.history.shown.clone() else {
            return false;
        };
        let unchanged = self.threads.history.retry.is_none()
            && environment.is_none_or(|environment| environment == key.0)
            && match (
                handed_over_read(saved, &key),
                self.shown_reading_position(cx),
            ) {
                (Read::Latest, None) => self
                    .selected_timeline()
                    .is_none_or(|thread| !thread.has_newer_history),
                (Read::Return(handed), Some(shown)) => {
                    handed.item == shown.item
                        && (f32::from(handed.offset) - f32::from(shown.offset)).abs()
                            < RETURN_TOLERANCE_PX
                }
                _ => false,
            };
        if unchanged {
            // GO parks the shown thread too; it is on screen, not parked.
            self.threads.history.positions.remove(&key);
            return false;
        }
        self.return_shown_thread(saved, cx);
        true
    }

    /// The item the reader was last at in `thread_id` of `environment`: where the shown thread is
    /// being read to, else its parked position. `None` for its latest messages.
    pub(in crate::app) fn parked_reading_item(
        &self,
        environment: &str,
        thread_id: &str,
    ) -> Option<String> {
        let history = &self.threads.history;
        let key = (environment.to_owned(), thread_id.to_owned());
        if history.shown.as_ref() == Some(&key)
            && let Some(Read::Return(position)) = &history.destination
        {
            return Some(position.item.clone());
        }
        history
            .positions
            .get(&key)
            .map(|(_, position)| position.item.clone())
    }

    /// Parks the reading positions a saved session kept (newest first), so opening any of those
    /// threads returns to where the reader was, the restored thread included.
    pub(in crate::app) fn seed_reading_positions(&mut self, saved: &[SavedReadingPosition]) {
        let history = &mut self.threads.history;
        for position in saved.iter().rev() {
            if !position.offset_px.is_finite() {
                continue;
            }
            history.parked += 1;
            history.positions.insert(
                (position.environment.clone(), position.thread_id.clone()),
                (
                    history.parked,
                    ReadingPosition {
                        item: position.item.clone(),
                        offset: px(position.offset_px),
                    },
                ),
            );
        }
    }

    fn reconcile_history(&mut self, next: Option<&Key>, cx: &Context<'_, Self>) {
        // A new engine or authoritative snapshot invalidates the outstanding ticket.
        // Reissue a direct jump against the replacement, but never restart an edge read.
        if let Some(flight) = &self.threads.history.flight
            && (flight.engine
                != next
                    .and_then(|(env, _)| self.threads.engines.get(env))
                    .map(|s| s.generation)
                || self
                    .selected_timeline()
                    .is_none_or(|t| !t.loading_earlier && !t.loading_newer))
        {
            let destination = (!flight.read.edge()).then(|| flight.read.clone());
            self.cancel_history();
            self.threads.history.destination = destination;
        }
        if self.threads.history.awaiting_snapshot {
            if self
                .selected_timeline()
                .is_some_and(|thread| !thread.loading_newer)
            {
                self.threads.history.awaiting_snapshot = false;
                self.threads.history.destination = Some(Read::Latest);
            }
            return;
        }
        let history = &self.threads.history;
        // An authoritative snapshot may replace a historical window with the live tail.
        if let Some(key) = next
            && history.destination.is_none()
            && history.flight.is_none()
            && history.retry.is_none()
        {
            let position = self.chat.read(cx).reading_position();
            if let Some(position) = position.as_ref()
                && !self
                    .selected_timeline()
                    .is_some_and(|t| self.entry_is_displayed(t, &position.item, cx))
            {
                self.threads.history.destination = Some(Read::Return(position.clone()));
            } else {
                self.pin_history(key, position.as_ref());
            }
        }
    }

    fn entry_is_displayed(
        &self,
        state: &conn_state::ThreadState,
        item_id: &str,
        cx: &gpui_kit::App,
    ) -> bool {
        state.entries.iter().any(|e| e.id() == item_id)
            || state.live_preview(item_id).is_some()
            || self.chat.read(cx).has_optimistic_entry(item_id)
    }

    fn pin_history(&mut self, (env, id): &Key, position: Option<&ReadingPosition>) {
        // Ephemeral overlays (live previews / optimistic sends) are not in durable `entries`;
        // pin the last durable entry instead so `bound_live` still respects the reader's anchor.
        let durable_item: Option<String> = position.and_then(|pos| {
            let state = self.thread(id)?;
            if state.entries.iter().any(|e| e.id() == pos.item) {
                Some(pos.item.clone())
            } else {
                state.entries.last().map(|e| e.id().to_owned())
            }
        });
        let item = durable_item.as_deref();
        if let Some(slot) = self.threads.engines.get_mut(env) {
            slot.engine.set_history_anchor(id, item);
        } else if let Some(state) = self.threads.local.get_mut(id) {
            state.set_history_anchor(item);
        }
    }

    fn cancel_history(&mut self) {
        if std::mem::take(&mut self.threads.history.awaiting_snapshot)
            && let Some((_, id)) = &self.threads.history.shown
            && let Some(state) = self.threads.local.get_mut(id)
        {
            state.loading_newer = false;
        }
        let Some(flight) = self.threads.history.flight.take() else {
            return;
        };
        let Some((env, id)) = &self.threads.history.shown else {
            return;
        };
        if let Some(generation) = flight.engine {
            if let Some(slot) = self
                .threads
                .engines
                .get_mut(env)
                .filter(|s| s.generation == generation)
            {
                flight.read.finish(&mut slot.engine, id, None);
            }
        } else if let Some(thread) = self.threads.local.get_mut(id) {
            thread.loading_newer = false;
            thread.loading_earlier = false;
        }
    }

    pub(in crate::app) fn navigate_history(
        &mut self,
        thread: &str,
        action: &HistoryAction,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(key) = self
            .threads
            .history
            .shown
            .clone()
            .filter(|(_, id)| id == thread)
        else {
            return;
        };
        let read = match action {
            HistoryAction::Outline => {
                self.refresh_selected_outline(cx);
                return;
            }
            HistoryAction::Scrolled | HistoryAction::Older | HistoryAction::Newer => {
                let position = self.chat.read(cx).reading_position();
                self.pin_history(&key, position.as_ref());
                if let Some(flight) = &self.threads.history.flight {
                    // A long-running prepend must not evict the tail after scrolling back down.
                    if position.is_none() && matches!(flight.read, Read::Older) {
                        self.cancel_history();
                        self.sync_chat(cx);
                    }
                    return;
                }
                if self.threads.history.awaiting_snapshot {
                    return;
                }
                match action {
                    HistoryAction::Older => Read::Older,
                    HistoryAction::Newer => Read::Newer,
                    _ => return,
                }
            }
            HistoryAction::Prompt(id) => Read::Prompt(id.clone()),
            HistoryAction::Latest => Read::Latest,
            HistoryAction::Retry => {
                let Some(read) = self.threads.history.retry.take() else {
                    return;
                };
                read
            }
        };
        self.cancel_history();
        self.threads.history.retry = None;
        self.chat
            .update(cx, |chat, cx| chat.history_error(false, cx));
        self.threads.history.destination = Some(read);
        self.restore_history(cx);
        self.sync_chat(cx);
    }

    /// Satisfy a jump in memory first. An absent anchor needs one seek, never a cursor walk.
    pub(in crate::app) fn restore_history(&mut self, cx: &mut Context<'_, Self>) {
        let Some(read) = self.threads.history.destination.take() else {
            return;
        };
        let Some(key) = self.threads.history.shown.clone() else {
            return;
        };
        let Some(state) = self.thread(&key.1) else {
            self.threads.history.destination = Some(read);
            return;
        };
        if state.deleted {
            return;
        }
        if matches!(read, Read::Latest) && !state.has_newer_history {
            note_history_in_memory(&read);
            self.pin_history(&key, None);
            self.chat.update(cx, |chat, cx| chat.follow_latest(cx));
            return;
        }
        if let Some(item) = read.target()
            && self.entry_is_displayed(state, item, cx)
        {
            note_history_in_memory(&read);
            self.chat.update(cx, |chat, cx| {
                if let Read::Return(position) = &read {
                    chat.restore_position(position);
                    cx.notify();
                } else {
                    chat.show_prompt(item, cx);
                }
            });
            let position = self.chat.read(cx).reading_position();
            self.pin_history(&key, position.as_ref());
            return;
        }
        if state.entries.is_empty() && state.sequence.is_none() {
            self.threads.history.destination = Some(read);
            return;
        }
        if matches!(read, Read::Older) && !state.has_more_history
            || matches!(read, Read::Newer) && !state.has_newer_history
        {
            return;
        }
        self.start_history(key, read, cx);
    }

    fn start_history(&mut self, key: Key, read: Read, cx: &mut Context<'_, Self>) {
        self.threads.generation = self.threads.generation.wrapping_add(1);
        let ticket = self.threads.generation;
        let (env, id) = &key;
        if let Some(slot) = self.threads.engines.get_mut(env) {
            if slot.engine.is_loading(id) {
                self.threads.history.destination = Some(read);
                return;
            }
            let pending = match &read {
                Read::Older => slot.engine.older(id),
                Read::Newer => slot.engine.newer(id),
                Read::Prompt(item) => slot.engine.seek(id, item),
                Read::Return(position) => slot.engine.seek(id, &position.item),
                Read::Latest => slot.engine.latest(id),
            };
            let Some(pending) = pending else {
                self.history_failed(read, cx);
                return;
            };
            let generation = slot.generation;
            #[cfg(test)]
            let hold = {
                let history = &mut self.threads.history;
                if matches!(read, Read::Older) {
                    history.older_reads += 1;
                }
                history.hold_next_read.take()
            };
            self.threads.history.flight = Some(Flight {
                ticket,
                engine: Some(generation),
                read,
                started: std::time::Instant::now(),
            });
            cx.spawn(async move |this, cx| {
                let window = pending.await.ok().flatten();
                #[cfg(test)]
                if let Some(hold) = hold {
                    let _ = hold.await;
                }
                let _ = this.update(cx, |app, cx| {
                    let Some(flight) = app.take_history(&key, ticket) else {
                        return;
                    };
                    let Some(slot) = app
                        .threads
                        .engines
                        .get_mut(&key.0)
                        .filter(|s| s.generation == generation)
                    else {
                        return;
                    };
                    let applied = flight.read.finish(&mut slot.engine, &key.1, window);
                    app.history_finished(flight.read, applied, cx);
                });
            })
            .detach();
        } else {
            self.read_plain_history(key, ticket, read, cx);
        }
    }

    fn take_history(&mut self, key: &Key, ticket: u64) -> Option<Flight> {
        let history = &mut self.threads.history;
        if history.shown.as_ref() != Some(key) {
            return None;
        }
        let flight = history.flight.take_if(|flight| flight.ticket == ticket)?;
        if crate::handover::waiting() {
            crate::handover::note(format_args!(
                "history ms={} read={} source={}",
                flight.started.elapsed().as_millis(),
                flight.read.label(),
                if flight.engine.is_some() {
                    "device_engine"
                } else {
                    "server_page"
                },
            ));
        }
        Some(flight)
    }

    fn history_finished(&mut self, read: Read, applied: bool, cx: &mut Context<'_, Self>) {
        let state = self.selected_timeline();
        let latest_behind =
            matches!(read, Read::Latest) && state.is_some_and(|s| s.has_newer_history);
        if !applied || latest_behind {
            self.history_failed(read, cx);
        } else if !read.edge() {
            // Invalid or deleted anchors resolve to a bounded tail. Never retry them in a loop.
            let present = read.target().is_some_and(|item| {
                self.selected_timeline()
                    .is_some_and(|t| self.entry_is_displayed(t, item, cx))
            });
            self.threads.history.destination = Some(if present { read } else { Read::Latest });
        } else if let Some(position) = self.chat.read(cx).reading_position()
            && state.is_some_and(|s| {
                !s.has_newer_history && !self.entry_is_displayed(s, &position.item, cx)
            })
        {
            // An invalidated edge was replaced by the live page.
            self.threads.history.destination = Some(Read::Latest);
        }
        self.sync_chat(cx);
        cx.notify();
    }

    fn history_failed(&mut self, read: Read, cx: &mut Context<'_, Self>) {
        self.threads.history.retry = Some(read);
        self.chat
            .update(cx, |chat, cx| chat.history_error(true, cx));
    }

    /// A device database that could not open still supports one HTTP page per gesture.
    fn read_plain_history(
        &mut self,
        key: Key,
        ticket: u64,
        read: Read,
        cx: &mut Context<'_, Self>,
    ) {
        let id = &key.1;
        if !self.thread_connected(id) {
            self.history_failed(read, cx);
            return;
        }
        if matches!(read, Read::Latest) {
            if let Some(connection) = self.connection_for_thread(id) {
                self.refresh_plain_tail(id, &connection);
            } else {
                self.history_failed(read, cx);
            }
            return;
        }
        let Some(thread) = self.threads.local.get_mut(id) else {
            return;
        };
        let before_item = thread.history_cursor.is_none();
        let Some(boundary) = read.plain_boundary(thread, before_item).map(str::to_owned) else {
            self.history_failed(read, cx);
            return;
        };
        thread.loading_earlier = !matches!(read, Read::Newer);
        thread.loading_newer = !matches!(read, Read::Older);
        self.threads.history.flight = Some(Flight {
            ticket,
            engine: None,
            read: read.clone(),
            started: std::time::Instant::now(),
        });
        let request = PlainRequest {
            key,
            ticket,
            generation: self.connection_gen,
            boundary,
            before_item,
        };
        #[cfg(test)]
        if let Some(requests) = &mut self.threads.history.plain_requests {
            requests.push(request);
            return;
        }
        let Some(connection) = self.connection_for_thread(&request.key.1) else {
            self.cancel_history();
            self.history_failed(read, cx);
            return;
        };
        cx.spawn(async move |this, cx| {
            let id = &request.key.1;
            let boundary = &request.boundary;
            let result = match read {
                Read::Older if request.before_item => {
                    connection.fetch_thread_history_before(id, boundary).await
                }
                Read::Older => connection.fetch_thread_history_page(id, boundary).await,
                Read::Newer => connection.fetch_thread_history_after(id, boundary).await,
                _ => connection.fetch_thread_history_around(id, boundary).await,
            };
            let _ = this.update(cx, |app, cx| app.finish_plain_history(request, result, cx));
        })
        .detach();
    }

    fn finish_plain_history(
        &mut self,
        request: PlainRequest,
        result: Result<OrchestrationV2ThreadHistoryPage, ClientError>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(Flight { read, .. }) = self.take_history(&request.key, request.ticket) else {
            return;
        };
        if request.generation != self.connection_gen
            || self.threads.engines.contains_key(&request.key.0)
        {
            return;
        }
        let id = &request.key.1;
        let Some(thread) = self.threads.local.get_mut(id) else {
            return;
        };
        // Live trimming can move an edge while the HTTP request is in transit.
        if read.plain_boundary(thread, request.before_item) != Some(request.boundary.as_str()) {
            thread.loading_earlier = false;
            thread.loading_newer = false;
            self.sync_chat(cx);
            return;
        }
        if !thread.loading_earlier && !thread.loading_newer {
            // A snapshot replaced the window while the read was outstanding.
            self.sync_chat(cx);
            return;
        }
        thread.loading_earlier = false;
        thread.loading_newer = false;
        match result {
            Ok(mut page) => {
                if thread
                    .sequence
                    .is_some_and(|seq| seq > page.snapshot_sequence)
                {
                    page.has_newer = Some(true);
                }
                match read {
                    Read::Older => thread.prepend_history_page(page),
                    Read::Newer => thread.append_history_page(page),
                    _ => thread.replace_history_page(page),
                };
                self.history_finished(read, true, cx);
            }
            Err(error) if conn_client::is_invalid_history_cursor(&error) => {
                if let Some(connection) = self.connection_for_thread(id) {
                    self.refresh_plain_tail(id, &connection);
                }
                self.sync_chat(cx);
            }
            Err(_) => self.history_finished(read, false, cx),
        }
    }

    fn refresh_plain_tail(&mut self, id: &str, connection: &conn_client::Connection) {
        connection.unsubscribe_thread(id);
        connection.subscribe_thread(id);
        if let Some(thread) = self.threads.local.get_mut(id) {
            thread.set_history_anchor(None);
            thread.loading_newer = true;
            self.threads.history.awaiting_snapshot = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_tests::{
        details_tasks::{THREAD, snapshot},
        mount_app,
    };
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn history_timeout_keeps_the_cursor_and_a_stale_reply_cannot_finish_the_retry(
        cx: &mut TestAppContext,
    ) {
        let (_, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut state = conn_state::ThreadState::new(THREAD);
                state.apply(
                    conn_contract::from_json(snapshot(Some("older"), false)).expect("snapshot"),
                );
                let expected = state.entries.clone();
                app.server_url = Some("server-a".into());
                app.status = Some(conn_client::ConnectionStatus::Connected);
                app.threads.history.plain_requests = Some(Vec::new());
                app.set_thread_for_test(THREAD.into(), state, cx);
                let request = |app: &mut ConnMacApp| {
                    let requests = app
                        .threads
                        .history
                        .plain_requests
                        .as_mut()
                        .expect("capturing");
                    assert_eq!(requests.len(), 1, "one request per gesture");
                    let request = requests.pop().expect("history request");
                    assert_eq!(request.boundary, "older");
                    assert!(!request.before_item, "use the server cursor");
                    request
                };
                app.navigate_history(THREAD, &HistoryAction::Older, cx);
                let first = request(app);
                app.finish_plain_history(
                    first.clone(),
                    Err(ClientError::Connection("timeout".into())),
                    cx,
                );
                let thread = app.selected_timeline().expect("still visible");
                assert_eq!(thread.entries, expected);
                assert_eq!(thread.history_cursor.as_deref(), Some("older"));
                assert!(
                    thread.has_more_history && !thread.loading_earlier,
                    "retry enabled"
                );
                assert!(
                    matches!(app.threads.history.retry, Some(Read::Older)),
                    "same edge"
                );
                assert!(
                    app.threads.history.flight.is_none(),
                    "no automatic retry loop"
                );

                app.navigate_history(THREAD, &HistoryAction::Retry, cx);
                let retry = request(app);
                assert_ne!(retry.ticket, first.ticket);
                assert_eq!(retry.key, first.key);
                let page: OrchestrationV2ThreadHistoryPage =
                    conn_contract::from_json(serde_json::json!({
                        "items":[crate::ui_tests::details_tasks::receipt()],
                        "hasMoreHistory":false,"snapshotSequence":42
                    }))
                    .expect("older page");
                let mut other = retry.clone();
                other.key.0 = "other-server".into();
                for stale in [first, other] {
                    app.finish_plain_history(stale, Ok(page.clone()), cx);
                    let thread = app.selected_timeline().expect("retry still visible");
                    assert_eq!(thread.entries, expected);
                    assert_eq!(thread.history_cursor.as_deref(), Some("older"));
                    assert!(thread.has_more_history && thread.loading_earlier);
                    assert_eq!(
                        app.threads.history.flight.as_ref().map(|f| f.ticket),
                        Some(retry.ticket),
                        "only the retry can complete"
                    );
                }
                app.finish_plain_history(retry, Ok(page), cx);
                let thread = app.selected_timeline().expect("thread");
                assert!(
                    !thread.has_more_history && !thread.loading_earlier,
                    "retry reached the beginning"
                );
                assert!(thread.history_cursor.is_none(), "consumed the last cursor");
                assert!(
                    matches!(
                        thread.entries.first(),
                        Some(conn_state::TimelineEntry::OrbitTask { .. })
                    ),
                    "retry prepended the task receipt"
                );
                assert_eq!(&thread.entries[1..], expected.as_slice());
                assert!(app.threads.history.flight.is_none(), "retry finished");
                assert!(app.threads.history.retry.is_none(), "error cleared");
                // The engine resolved a deleted anchor to the live page.
                app.history_finished(
                    Read::Return(ReadingPosition {
                        item: "deleted".to_owned(),
                        offset: gpui_kit::px(4.),
                    }),
                    true,
                    cx,
                );
                assert!(app.threads.history.flight.is_none(), "no repeat seek");
                assert_eq!(app.chat.read(cx).reading_position(), None);
            })
        });
    }

    /// An update handover's GO for the thread the guest already loaded leaves its history read
    /// alone, unless the reader moved since.
    #[gpui_kit::test]
    fn a_handover_keeps_the_shown_threads_read_unless_the_reader_moved(cx: &mut TestAppContext) {
        let (_, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut state = conn_state::ThreadState::new(THREAD);
                state.apply(
                    conn_contract::from_json(snapshot(Some("older"), false)).expect("snapshot"),
                );
                app.server_url = Some("server-a".into());
                app.status = Some(conn_client::ConnectionStatus::Connected);
                app.threads.history.plain_requests = Some(Vec::new());
                app.set_thread_for_test(THREAD.into(), state, cx);
                app.threads.history.destination = Some(Read::Return(ReadingPosition {
                    item: "item-far".to_owned(),
                    offset: px(12.),
                }));
                let saved = |item: &str, offset_px| {
                    vec![SavedReadingPosition {
                        environment: "server-a".to_owned(),
                        thread_id: THREAD.to_owned(),
                        item: item.to_owned(),
                        offset_px,
                    }]
                };
                let heading = |app: &ConnMacApp| {
                    let history = &app.threads.history;
                    let read = history
                        .destination
                        .as_ref()
                        .or(history.flight.as_ref().map(|flight| &flight.read))
                        .or(history.retry.as_ref());
                    match read {
                        Some(Read::Return(position)) => Some(position.item.clone()),
                        _ => None,
                    }
                };

                assert!(
                    !app.return_shown_thread_if_moved(
                        &saved("item-far", 12.2),
                        Some("server-a"),
                        cx
                    ),
                    "the same place, give or take layout rounding"
                );
                assert_eq!(
                    heading(app).as_deref(),
                    Some("item-far"),
                    "the read goes on"
                );
                assert!(
                    app.threads.history.positions.is_empty(),
                    "the shown thread is not parked"
                );
                assert!(
                    app.return_shown_thread_if_moved(
                        &saved("item-far", 12.0),
                        Some("server-b"),
                        cx
                    ),
                    "the same thread id in another environment is read again"
                );

                assert!(
                    app.return_shown_thread_if_moved(
                        &saved("item-near", 3.0),
                        Some("server-a"),
                        cx
                    ),
                    "the reader moved"
                );
                assert_eq!(heading(app).as_deref(), Some("item-near"));
            })
        });
    }
}
