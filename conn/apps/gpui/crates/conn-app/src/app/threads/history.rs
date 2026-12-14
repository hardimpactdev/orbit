//! One history read for the selected chat. Only the location survives leaving the thread.
//! The engine owns all cached pages and merges live traffic into the bounded window.

use std::collections::HashMap;

use conn_cache::{Engine, Window};
use conn_client::ClientError;
use conn_contract::OrchestrationV2ThreadHistoryPage;
use gpui_kit::Context;

use super::ConnApp;
use crate::chat::{HistoryAction, ReadingPosition};

type Key = (String, String);

#[derive(Default)]
pub(super) struct History {
    shown: Option<Key>,
    positions: HashMap<Key, ReadingPosition>,
    /// Wait for the first device read or snapshot before attempting a return.
    destination: Option<Read>,
    flight: Option<Flight>,
    retry: Option<Read>,
    /// A plain connection gets its latest page from the next bounded snapshot.
    awaiting_snapshot: bool,
}

struct Flight {
    ticket: u64,
    engine: Option<u64>,
    read: Read,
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

impl ConnApp {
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

        let history = &self.threads.history;
        if let Some(key) = history.shown.clone() {
            // A second switch before a seek finishes must not save the temporary tail.
            let returning = history
                .destination
                .as_ref()
                .or_else(|| history.flight.as_ref().map(|flight| &flight.read))
                .or(history
                    .retry
                    .as_ref()
                    .filter(|read| matches!(read, Read::Return(_))));
            let position = match returning {
                Some(Read::Return(position)) => Some(position.clone()),
                Some(Read::Latest) => None,
                _ if history.awaiting_snapshot => None,
                _ => self.chat.read(cx).reading_position(),
            };
            self.pin_history(&key, position.as_ref());
            if let Some(position) = position {
                self.threads.history.positions.insert(key, position);
            } else {
                self.threads.history.positions.remove(&key);
            }
        }
        self.cancel_history();
        let history = &mut self.threads.history;
        history.retry = None;
        history.destination = next.as_ref().map(|key| {
            history
                .positions
                .remove(key)
                .map_or(Read::Latest, Read::Return)
        });
        history.shown = next;
        self.chat
            .update(cx, |chat, cx| chat.history_error(false, cx));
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
                    .is_some_and(|t| t.entries.iter().any(|e| e.id() == position.item))
            {
                self.threads.history.destination = Some(Read::Return(position.clone()));
            } else {
                self.pin_history(key, position.as_ref());
            }
        }
    }

    fn pin_history(&mut self, (env, id): &Key, position: Option<&ReadingPosition>) {
        let item = position.map(|pos| pos.item.as_str());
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
            self.pin_history(&key, None);
            self.chat.update(cx, |chat, cx| chat.follow_latest(cx));
            return;
        }
        if let Some(item) = read.target()
            && state.entries.iter().any(|e| e.id() == item)
        {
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
            self.threads.history.flight = Some(Flight {
                ticket,
                engine: Some(generation),
                read,
            });
            cx.spawn(async move |this, cx| {
                let window = pending.await.ok().flatten();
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
        history.flight.take_if(|flight| flight.ticket == ticket)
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
                    .is_some_and(|t| t.entries.iter().any(|e| e.id() == item))
            });
            self.threads.history.destination = Some(if present { read } else { Read::Latest });
        } else if let Some(position) = self.chat.read(cx).reading_position()
            && state.is_some_and(|s| {
                !s.has_newer_history && !s.entries.iter().any(|e| e.id() == position.item)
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
        let Some(connection) = self
            .connection_for_thread(id)
            .filter(|_| self.thread_connected(id))
        else {
            self.history_failed(read, cx);
            return;
        };
        if matches!(read, Read::Latest) {
            self.refresh_plain_tail(id, &connection);
            return;
        }
        let Some(thread) = self.threads.local.get_mut(id) else {
            return;
        };
        let before_item = thread.history_cursor.is_none();
        let boundary = match &read {
            Read::Older if before_item => thread.entries.first().map(conn_state::TimelineEntry::id),
            Read::Older => thread.history_cursor.as_deref(),
            Read::Newer => thread.newer_item_id(),
            _ => read.target(),
        }
        .map(str::to_owned);
        let Some(boundary) = boundary else {
            self.history_failed(read, cx);
            return;
        };
        thread.loading_earlier = !matches!(read, Read::Newer);
        thread.loading_newer = !matches!(read, Read::Older);
        self.threads.history.flight = Some(Flight {
            ticket,
            engine: None,
            read: read.clone(),
        });
        let generation = self.connection_gen;
        cx.spawn(async move |this, cx| {
            let result = match read {
                Read::Older if before_item => {
                    connection
                        .fetch_thread_history_before(&key.1, &boundary)
                        .await
                }
                Read::Older => {
                    connection
                        .fetch_thread_history_page(&key.1, &boundary)
                        .await
                }
                Read::Newer => {
                    connection
                        .fetch_thread_history_after(&key.1, &boundary)
                        .await
                }
                _ => {
                    connection
                        .fetch_thread_history_around(&key.1, &boundary)
                        .await
                }
            };
            let _ = this.update(cx, |app, cx| {
                if app.take_history(&key, ticket).is_none()
                    || generation != app.connection_gen
                    || app.threads.engines.contains_key(&key.0)
                {
                    return;
                }
                // Live trimming can move an edge while the HTTP request is in transit.
                if let Some(state) = app.threads.local.get_mut(&key.1) {
                    let edge = match read {
                        Read::Older if before_item => {
                            state.entries.first().map(conn_state::TimelineEntry::id)
                        }
                        Read::Older => state.history_cursor.as_deref(),
                        Read::Newer => state.newer_item_id(),
                        _ => Some(boundary.as_str()),
                    };
                    if edge != Some(boundary.as_str()) {
                        state.loading_earlier = false;
                        state.loading_newer = false;
                        app.sync_chat(cx);
                        return;
                    }
                }
                app.finish_plain_history(&key.1, read, result, cx);
            });
        })
        .detach();
    }

    fn finish_plain_history(
        &mut self,
        id: &str,
        read: Read,
        result: Result<OrchestrationV2ThreadHistoryPage, ClientError>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(thread) = self.threads.local.get_mut(id) else {
            return;
        };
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
                let config = conn_client::ServerConfig {
                    http_base_url: url::Url::parse("http://127.0.0.1:9").expect("test server"),
                    credential: conn_client::Credential::Bearer("test".into()),
                };
                app.server_url = Some(config.http_base_url.to_string());
                app.status = Some(conn_client::ConnectionStatus::Connected);
                app.connection =
                    Some(conn_client::Connection::start(config, crate::live::RT.handle()).0);
                app.set_thread_for_test(THREAD.into(), state, cx);
                app.navigate_history(THREAD, &HistoryAction::Older, cx);
                let key = app.threads.history.shown.clone().expect("selected");
                let first = app.threads.history.flight.take().expect("older request");
                app.finish_plain_history(
                    THREAD,
                    first.read,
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
                let retry = app.threads.history.flight.as_ref().expect("retry").ticket;
                assert!(
                    app.take_history(&key, first.ticket).is_none(),
                    "first request timed out"
                );
                let other = ("other-server".to_owned(), key.1.clone());
                assert!(
                    app.take_history(&other, retry).is_none(),
                    "different environment"
                );
                assert!(
                    app.take_history(&key, retry).is_some(),
                    "only the retry can complete"
                );
                let page = conn_contract::from_json(serde_json::json!({
                    "items":[crate::ui_tests::details_tasks::receipt()],
                    "hasMoreHistory":false,"snapshotSequence":42
                }))
                .expect("older page");
                app.finish_plain_history(THREAD, Read::Older, Ok(page), cx);
                assert!(
                    !app.selected_timeline().expect("thread").has_more_history,
                    "retry reached the beginning"
                );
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
}
