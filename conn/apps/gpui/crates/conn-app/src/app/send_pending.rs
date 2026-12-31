//! Messages on their way to the server.
//!
//! A typed message is saved in the device outbox (`conn_cache::outbox`, in the thread database)
//! before the composer lets go of it, and only then dispatched. It shows at once as a row in the
//! tray above the composer, offline too, and stays there through disconnects and restarts until
//! the thread's own row for it arrives. Each thread's messages go one at a time, in order; other
//! threads never wait on it. A dispatch that ends without an answer goes again on its own with the
//! same ids (the server dedupes by `commandId`), so a message lands once. A refusal is terminal:
//! the row says "Not sent" until the user edits or discards it.
//!
//! While the server has not got a message, its row offers Edit (in the composer) and Remove.
//! Once a dispatch may have reached the server, the row offers nothing until the server answers.
//! The thread's queue controls take over once the server's own queued row shows.
//!
//! A generated message (`/compact` from the context meter) is not typed, so it is not kept: it
//! goes once, and a failure only shows an error.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use conn_cache::{
    NewMessage, Outbox, OutboxEntry, OutboxFile, OutboxScope, OutboxState, SendIntent,
};
use conn_client::{ClientError, Connection};
use conn_contract::ChatAttachment;
use futures::future::Either;
use gpui_kit::Context;

use super::ConnMacApp;
use crate::chat::{PendingSendRow, PendingSendState};

/// How long one dispatch waits for the server before it counts as unanswered.
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(60);
/// A send on a live connection shows its row only after this long, so a normal send does not
/// flash one.
pub(crate) const SLOW_SEND_AFTER: Duration = Duration::from_millis(500);

/// One generated message the server has not taken yet.
#[derive(Clone, Debug)]
struct GeneratedSend {
    id: u64,
    thread_id: String,
    text: String,
    attachment_count: usize,
    slow: bool,
}

/// How a generated send ended.
#[derive(Debug)]
pub(crate) enum SendOutcome {
    Sent,
    Failed(String),
}

impl SendOutcome {
    fn of(result: Result<serde_json::Value, ClientError>) -> Self {
        match result {
            Ok(_) => Self::Sent,
            Err(err) => Self::Failed(format!(
                "Send failed: {}",
                crate::commands::format_client_error(&err)
            )),
        }
    }
}

/// The app's messages on their way: the device outbox and the generated sends in flight.
#[derive(Debug, Default)]
pub(crate) struct PendingSends {
    next_id: u64,
    generated: Vec<GeneratedSend>,
    /// The device database the outbox lives in; without one, sends are refused.
    path: Option<PathBuf>,
    /// Keeps the outbox in memory when there is no `path` (tests only): a message saved there
    /// would not outlive the process.
    memory_without_path: bool,
    /// The open outbox and the account it was opened for.
    store: Option<Outbox>,
    /// The outbox's entries for the current account, in send order, as last read.
    entries: Vec<OutboxEntry>,
    /// Monotonic counter bumped on every local outbox mutation or reload so an off-thread
    /// delivery reload never clobbers a message enqueued/edited/cancelled in the meantime.
    revision: u64,
    /// The entries this process is dispatching now.
    delivering: HashSet<String>,
    /// When the scheduled retry wake fires (Unix ms), if one is scheduled.
    wake_at: Option<i64>,
    /// The account whose outbox would not open; only a send tries it again.
    failed_account: Option<String>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The outbox's network side: the thread's connection.
struct Wire(Connection);

impl conn_cache::Transport for Wire {
    fn dispatch(
        &self,
        command: conn_contract::OrchestrationV2Command,
    ) -> impl std::future::Future<Output = Result<serde_json::Value, ClientError>> + Send {
        let connection = self.0.clone();
        async move { connection.dispatch_command(command).await }
    }

    fn upload(
        &self,
        _file: &OutboxFile,
    ) -> impl std::future::Future<Output = Result<ChatAttachment, conn_cache::UploadFailure>> + Send
    {
        // The desktop composer uploads files before Send: every saved file is already uploaded.
        std::future::ready(Err(conn_cache::UploadFailure::Unavailable(
            "this file was not uploaded".to_owned(),
        )))
    }
}

/// Why a typed send waits while an update hands over.
pub(super) const FINISHING_UPDATE: &str = "Finishing the update — please send again in a moment.";

impl PendingSends {
    /// The outbox in the device database at `path`, opened whether or not threads are cached.
    pub(crate) fn with_path(path: Option<PathBuf>) -> Self {
        Self {
            path,
            memory_without_path: cfg!(test),
            ..Self::default()
        }
    }

    /// Keeps the outbox in the device database at `path`.
    #[cfg(test)]
    pub(crate) fn set_path(&mut self, path: Option<PathBuf>) {
        if self.path != path {
            self.path = path;
            self.store = None;
            self.entries.clear();
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// The outbox of `account`, opened (and recovered after a restart) on first use. An entry the
    /// previous process left mid-send goes again with its ids.
    fn store(&mut self, account: &str) -> Result<Outbox, String> {
        if let Some(store) = &self.store
            && store.scope().account == account
        {
            return Ok(store.clone());
        }
        // Without the file the app refuses the send and keeps the draft.
        let path = match self.path.clone() {
            Some(path) => path,
            None if self.memory_without_path => PathBuf::from(":memory:"),
            None => {
                return Err(
                    "Could not save the message on this device: it has no app support folder."
                        .to_owned(),
                );
            }
        };
        // Another account's messages are not this one's to show or send.
        self.store = None;
        self.entries.clear();
        self.revision = self.revision.wrapping_add(1);
        let opened = (|| {
            if let Some(dir) = self.path.as_ref().and_then(|p| p.parent()) {
                std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
            }
            let scope = OutboxScope::new(account, "");
            crate::live::RT.block_on(async move {
                let outbox_file = conn_cache::outbox_path(&path);
                let legacy = (path != std::path::Path::new(":memory:")).then_some(path.as_path());
                let store = Outbox::open_dedicated(&outbox_file, legacy, scope)
                    .await
                    .map_err(|err| err.to_string())?;
                store.recover().await.map_err(|err| err.to_string())?;
                Ok::<_, String>(store)
            })
        })();
        let store = match opened {
            Ok(store) => store,
            Err(err) => {
                eprintln!("outbox: the device database would not open: {err}");
                self.failed_account = Some(account.to_owned());
                return Err(format!("Could not save the message on this device: {err}"));
            }
        };
        self.failed_account = None;
        self.store = Some(store.clone());
        self.delivering.clear();
        self.entries = crate::live::RT
            .block_on(store.list_account())
            .unwrap_or_default();
        Ok(store)
    }

    /// Opens `account`'s outbox unless it is open or would not open last time.
    fn ensure(&mut self, account: &str) {
        let open = self
            .store
            .as_ref()
            .is_some_and(|store| store.scope().account == account);
        if !open && self.failed_account.as_deref() != Some(account) {
            let _ = self.store(account);
        } else if !open {
            self.store = None;
            self.entries.clear();
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Reads the current account's entries again.
    fn reload(&mut self) {
        if let Some(store) = &self.store {
            match crate::live::RT.block_on(store.list_account()) {
                Ok(entries) => {
                    self.entries = entries;
                    self.revision = self.revision.wrapping_add(1);
                }
                Err(err) => eprintln!("outbox: read failed: {err}"),
            }
        }
    }

    /// The entries for `thread_id` on `environment`, in send order.
    fn thread_entries<'a>(
        &'a self,
        environment: &'a str,
        thread_id: &'a str,
    ) -> impl Iterator<Item = &'a OutboxEntry> + 'a {
        self.entries
            .iter()
            .filter(move |e| e.thread_id == thread_id && e.scope.environment == environment)
    }

    /// Splits `thread_id`'s pending sends into tray rows and optimistic timeline user bubbles so a
    /// single send never shows in both places at once. Offline, retrying, failed, queued,
    /// attachment, non-tail, and working-thread sends stay in the tray so their status and
    /// edit/discard controls remain available.
    pub(crate) fn presentation(
        &self,
        environment: Option<&str>,
        thread_id: &str,
        connected: bool,
        working: bool,
        at_tail: bool,
        now: i64,
    ) -> (Vec<PendingSendRow>, Vec<conn_state::TimelineEntry>) {
        let slow_ms = i64::try_from(SLOW_SEND_AFTER.as_millis()).unwrap_or(500);
        let mut rows = Vec::new();
        let mut optimistic = Vec::new();
        let mut can_show_optimistic = connected && !working && at_tail;
        if let Some(env) = environment {
            for entry in self.thread_entries(env, thread_id) {
                let is_optimistic = can_show_optimistic
                    // Messages with attachments carry temporary pre-claim upload ids; let the
                    // server's echo adopt `ChatView::sent_images` under the claimed server ids.
                    && entry.files.is_empty()
                    && entry.intent != SendIntent::Queue
                    && matches!(
                        entry.state,
                        OutboxState::Pending | OutboxState::Sending | OutboxState::Accepted
                    );
                if is_optimistic {
                    optimistic.push(conn_state::TimelineEntry::User {
                        id: format!("turn-item:{}", entry.message_id),
                        text: entry.text.clone(),
                        created_by_agent: false,
                        sender: None,
                        created_at: None,
                        attachments: Vec::new(),
                        is_steer: false,
                        review_comments: Vec::new(),
                        run_id: None,
                    });
                    continue;
                }
                // Outbox entries are FIFO per thread: once one entry needs the tray (offline,
                // retrying, rejected, queued, or carrying attachments), later entries behind it
                // stay in the tray instead of leapfrogging ahead into the timeline.
                can_show_optimistic = false;
                let state = match entry.state {
                    OutboxState::Pending | OutboxState::Sending if !connected => {
                        PendingSendState::Waiting
                    }
                    OutboxState::Retrying if !connected => PendingSendState::Waiting,
                    OutboxState::Pending | OutboxState::Sending => {
                        if now - entry.created_at < slow_ms {
                            continue;
                        }
                        PendingSendState::Sending
                    }
                    OutboxState::Retrying => PendingSendState::Retrying,
                    OutboxState::Accepted => PendingSendState::Accepted,
                    OutboxState::Rejected => PendingSendState::Failed,
                };
                let attachments: Vec<ChatAttachment> = entry
                    .files
                    .iter()
                    .filter_map(|file| match file {
                        OutboxFile::Uploaded { attachment } => {
                            conn_contract::from_json(attachment.clone()).ok()
                        }
                        OutboxFile::Local { .. } => None,
                    })
                    .collect();
                rows.push(PendingSendRow {
                    key: entry.message_id.clone(),
                    preview: crate::chat::queue_preview(&entry.text, entry.files.len()),
                    state,
                    detail: entry.error.clone(),
                    editable: entry.editable() && !self.delivering.contains(&entry.message_id),
                    text: entry.text.clone(),
                    attachments,
                });
            }
        }
        rows.extend(
            self.generated
                .iter()
                .filter(|send| send.thread_id == thread_id && (send.slow || !connected))
                .map(|send| {
                    PendingSendRow::new(send.id, &send.text, send.attachment_count, !connected)
                }),
        );
        (rows, optimistic)
    }

    /// Records a generated send that is on its way and returns its id.
    fn start_generated(&mut self, thread_id: &str, text: &str, attachment_count: usize) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        self.generated.push(GeneratedSend {
            id: self.next_id,
            thread_id: thread_id.to_owned(),
            text: text.to_owned(),
            attachment_count,
            slow: false,
        });
        self.next_id
    }

    fn mark_slow(&mut self, id: u64) -> bool {
        self.generated
            .iter_mut()
            .find(|send| send.id == id)
            .is_some_and(|send| {
                send.slow = true;
                true
            })
    }

    fn finish_generated(&mut self, id: u64) {
        self.generated.retain(|send| send.id != id);
    }

    /// Messages not yet acknowledged or shown back by the server, over every thread.
    #[cfg(test)]
    pub(crate) fn in_flight_for_test(&self) -> usize {
        self.generated.len()
            + self
                .entries
                .iter()
                .filter(|e| e.state != OutboxState::Accepted)
                .count()
    }

    #[cfg(test)]
    pub(crate) fn entries_for_test(&self) -> Vec<OutboxEntry> {
        self.entries.clone()
    }

    #[cfg(test)]
    pub(crate) fn store_for_test(&self) -> Option<Outbox> {
        self.store.clone()
    }
}

/// Who wrote a message: only a typed one is kept on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendOrigin {
    /// Typed in the composer.
    Typed,
    /// Made by the app, such as `/compact` from the context meter.
    Generated,
    /// A goal strip action. The engine decides how it meets a running turn: it stops the run that
    /// works toward the goal and goes first, or waits its turn.
    Goal,
}

impl ConnMacApp {
    /// Whose outbox is in use: the Orbit server this app is paired through, else the direct
    /// server. Another pairing never sees or sends these messages.
    pub(super) fn outbox_account(&self) -> String {
        match (&self.orbit.active_server_id, &self.server_url) {
            (Some(id), _) => format!("orbit:{id}"),
            (None, Some(url)) => format!("direct:{url}"),
            (None, None) => "none".to_owned(),
        }
    }

    /// Saves a typed message to `thread_id` in the outbox and starts its delivery. Returns the
    /// saved entry, or the error when it could not be saved: then nothing is sent and the caller
    /// keeps the draft.
    pub(super) fn enqueue_send(
        &mut self,
        thread_id: &str,
        text: &str,
        attachments: &[ChatAttachment],
        dispatch: crate::chat::SendDispatch,
        cx: &mut Context<'_, Self>,
    ) -> Result<OutboxEntry, String> {
        // Between an update handover's DONE and the old process's exit, the outbox is still
        // the old app's; the draft stays for a moment's resend.
        if crate::handover::outgoing_alive() {
            return Err(FINISHING_UPDATE.to_owned());
        }
        let Some(environment) = self.thread_env(thread_id).map(str::to_owned) else {
            return Err("This thread's server is not known.".to_owned());
        };
        let account = self.outbox_account();
        let store = self.sends.store(&account)?;
        let message = NewMessage {
            thread_id: thread_id.to_owned(),
            text: text.to_owned(),
            files: attachments
                .iter()
                .map(|attachment| OutboxFile::Uploaded {
                    attachment: conn_contract::to_json(attachment),
                })
                .collect(),
            intent: match dispatch {
                crate::chat::SendDispatch::Auto => SendIntent::Auto,
                crate::chat::SendDispatch::Queue => SendIntent::Queue,
                crate::chat::SendDispatch::Steer => SendIntent::Steer,
            },
            ids: None,
        };
        let scoped = store.for_scope(OutboxScope::new(account, environment));
        let entry = crate::live::RT
            .block_on(scoped.enqueue(message))
            .map_err(|err| format!("Could not save the message on this device: {err}"))?;
        self.sends.entries.push(entry.clone());
        self.sends.revision = self.sends.revision.wrapping_add(1);
        // A row for it shows once the send is slow; wake then to draw it.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SLOW_SEND_AFTER).await;
            let _ = this.update(cx, |app, cx| app.sync_pending_sends(cx));
        })
        .detach();
        self.pump_outbox(cx);
        self.sync_pending_sends(cx);
        Ok(entry)
    }

    /// Shows the selected thread's messages on their way, removes the ones its rows now show,
    /// and sends what can go.
    pub(super) fn sync_pending_sends(&mut self, cx: &mut Context<'_, Self>) {
        // A handover guest leaves the outbox to the outgoing app, which may still be sending
        // from it; it opens and recovers it once that process exits (`start_exclusive`).
        if crate::handover::outgoing_alive() {
            return;
        }
        let account = self.outbox_account();
        self.sends.ensure(&account);
        self.reconcile_outbox();
        self.pump_outbox(cx);
        let (rows, optimistic, selected_thread) = match self.layout.selected_thread_id.as_deref() {
            Some(thread_id) if self.draft.is_none() => {
                let env = self.thread_env(thread_id);
                let connected = self.thread_connected(thread_id);
                let thread = self.thread(thread_id);
                let working = thread.is_some_and(|t| t.working);
                let at_tail = thread.is_none_or(|t| !t.has_newer_history);
                let (rows, optimistic) =
                    self.sends
                        .presentation(env, thread_id, connected, working, at_tail, now_ms());
                (rows, optimistic, thread)
            }
            _ => (Vec::new(), Vec::new(), None),
        };
        self.chat.update(cx, |chat, cx| {
            chat.set_pending_sends(rows, cx);
            chat.set_optimistic_sends(optimistic, selected_thread, cx);
        });
    }

    /// Ends the entries whose message the thread in memory already shows, in whatever state:
    /// the row can come before the dispatch's answer.
    fn reconcile_outbox(&mut self) {
        if self.sends.entries.is_empty() {
            return;
        }
        let Some(store) = self.sends.store.clone() else {
            return;
        };
        let mut threads: Vec<(String, String)> = self
            .sends
            .entries
            .iter()
            .map(|e| (e.scope.environment.clone(), e.thread_id.clone()))
            .collect();
        threads.dedup();
        let mut changed = false;
        for (environment, thread_id) in threads {
            if self.thread_env(&thread_id) != Some(environment.as_str()) {
                continue;
            }
            let Some(thread) = self.thread(&thread_id) else {
                continue;
            };
            let pending: Vec<OutboxEntry> = self
                .sends
                .thread_entries(&environment, &thread_id)
                .cloned()
                .collect();
            let seen = conn_cache::seen_message_ids(&thread.entries, &pending);
            if seen.is_empty() {
                continue;
            }
            let scoped = store.for_scope(OutboxScope::new(
                store.scope().account.clone(),
                environment.clone(),
            ));
            if let Err(err) = crate::live::RT
                .block_on(scoped.reconcile(&thread_id, seen.iter().map(String::as_str)))
            {
                eprintln!("outbox: reconcile failed: {err}");
            }
            changed = true;
        }
        if changed {
            self.sends.reload();
        }
    }

    /// Starts the delivery of each thread's next message that can go now: its server is
    /// connected, it is this environment's thread, and it is pending or due to retry. Schedules a
    /// wake for the next retry.
    pub(super) fn pump_outbox(&mut self, cx: &mut Context<'_, Self>) {
        if self.sends.entries.is_empty() {
            return;
        }
        let Some(store) = self.sends.store.clone() else {
            return;
        };
        if store.scope().account != self.outbox_account() {
            // Another pairing: its messages stay on the device and never go here.
            return;
        }
        let now = now_ms();
        let mut heads: Vec<OutboxEntry> = Vec::new();
        let mut seen = HashSet::new();
        for entry in &self.sends.entries {
            if entry.state == OutboxState::Accepted {
                continue;
            }
            if seen.insert((entry.scope.environment.clone(), entry.thread_id.clone())) {
                heads.push(entry.clone());
            }
        }
        let mut next_wake: Option<i64> = None;
        for head in heads {
            if self.sends.delivering.contains(&head.message_id) {
                continue;
            }
            let due = match head.state {
                OutboxState::Pending => true,
                OutboxState::Retrying if head.retry_at <= now => true,
                OutboxState::Retrying => {
                    next_wake = Some(next_wake.map_or(head.retry_at, |at| at.min(head.retry_at)));
                    false
                }
                _ => false,
            };
            if !due
                || self.thread_env(&head.thread_id) != Some(head.scope.environment.as_str())
                || !self.thread_connected(&head.thread_id)
            {
                continue;
            }
            let Some(connection) = self.connection_for_thread(&head.thread_id) else {
                continue;
            };
            let thread = self.thread(&head.thread_id);
            let turn = conn_cache::TurnState {
                working: thread.is_some_and(|t| t.working),
                active_run_id: thread.and_then(|t| t.active_run_id().map(str::to_owned)),
            };
            self.sends.delivering.insert(head.message_id.clone());
            let scoped = store.for_scope(head.scope.clone());
            let reload_store = store.clone();
            let reload_account = store.scope().account.clone();
            let start_rev = self.sends.revision;
            let message_id = head.message_id.clone();
            let thread_id = head.thread_id.clone();
            let task = crate::live::RT.spawn(async move {
                let outcome = conn_cache::deliver(
                    &scoped,
                    &message_id,
                    &turn,
                    &Wire(connection),
                    SEND_TIMEOUT,
                )
                .await
                .map_err(|err| err.to_string());
                let entries = reload_store.list_account().await.ok();
                (outcome, entries)
            });
            let message_id = head.message_id.clone();
            cx.spawn(async move |this, cx| {
                let (settled, reloaded_entries) = match task.await {
                    Ok((outcome, entries)) => (outcome, entries),
                    Err(err) => (Err(err.to_string()), None),
                };
                let _ = this.update(cx, |app, cx| {
                    app.sends.delivering.remove(&message_id);
                    match &settled {
                        Ok(Some(entry)) if entry.state == OutboxState::Rejected => {
                            if app.layout.selected_thread_id.as_deref() == Some(thread_id.as_str())
                            {
                                let detail = entry.error.clone().unwrap_or_default();
                                app.chat.update(cx, |chat, cx| {
                                    chat.set_error(Some(format!("Message not sent. {detail}")), cx);
                                });
                            }
                        }
                        Ok(_) => {}
                        Err(err) => eprintln!("outbox: delivery failed: {err}"),
                    }
                    if let Some(entries) = reloaded_entries
                        && app.sends.revision == start_rev
                        && app
                            .sends
                            .store
                            .as_ref()
                            .is_some_and(|s| s.scope().account == reload_account)
                    {
                        app.sends.entries = entries;
                        app.sends.revision = app.sends.revision.wrapping_add(1);
                    } else {
                        app.sends.reload();
                    }
                    app.sync_pending_sends(cx);
                    cx.notify();
                });
            })
            .detach();
        }
        if let Some(at) = next_wake
            && self.sends.wake_at.is_none_or(|scheduled| at < scheduled)
        {
            self.sends.wake_at = Some(at);
            let wait = Duration::from_millis(u64::try_from((at - now).max(0)).unwrap_or(0));
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |app, cx| {
                    app.sends.wake_at = None;
                    app.sync_pending_sends(cx);
                });
            })
            .detach();
        }
    }

    /// Saves an edit of a message still on this device. It keeps its place; a refused one
    /// becomes a new message.
    pub(super) fn edit_local_send(
        &mut self,
        message_id: &str,
        text: &str,
        attachments: Option<&[ChatAttachment]>,
        cx: &mut Context<'_, Self>,
    ) {
        let result = self.with_entry_scope(message_id, |scoped| {
            let files: Option<Vec<OutboxFile>> = attachments.map(|attachments| {
                attachments
                    .iter()
                    .map(|a| OutboxFile::Uploaded {
                        attachment: conn_contract::to_json(a),
                    })
                    .collect()
            });
            crate::live::RT
                .block_on(scoped.edit(message_id, text, files.as_deref()))
                .map(|_| ())
        });
        self.after_local_change(result, "Could not update the message", cx);
    }

    /// Withdraws a message still on this device: it will never be sent.
    pub(super) fn cancel_local_send(&mut self, message_id: &str, cx: &mut Context<'_, Self>) {
        let result = self.with_entry_scope(message_id, |scoped| {
            crate::live::RT
                .block_on(scoped.cancel(message_id))
                .map(|_| ())
        });
        self.after_local_change(result, "Could not remove the message", cx);
    }

    fn with_entry_scope(
        &mut self,
        message_id: &str,
        change: impl FnOnce(&Outbox) -> Result<(), conn_cache::OutboxError>,
    ) -> Result<(), String> {
        if self.sends.delivering.contains(message_id) {
            return Err(conn_cache::OutboxError::InFlight.to_string());
        }
        let store = self.sends.store.clone().ok_or("The outbox is not open.")?;
        let scope = self
            .sends
            .entries
            .iter()
            .find(|e| e.message_id == message_id)
            .map(|e| e.scope.clone())
            .ok_or_else(|| conn_cache::OutboxError::Missing.to_string())?;
        change(&store.for_scope(scope)).map_err(|err| err.to_string())
    }

    fn after_local_change(
        &mut self,
        result: Result<(), String>,
        what: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if let Err(err) = result {
            self.chat.update(cx, |chat, cx| {
                chat.set_error(Some(format!("{what}: {err}")), cx)
            });
        }
        self.sends.reload();
        self.sync_pending_sends(cx);
        cx.notify();
    }

    /// Opens the outbox for the current account and sends what can go, as a start does.
    #[cfg(test)]
    pub(crate) fn open_outbox_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.sync_pending_sends(cx);
    }

    /// Sends a generated message once, at most [`SEND_TIMEOUT`]; a failure shows an error.
    pub(super) fn run_generated_send(
        &mut self,
        send: GeneratedOutgoing,
        cx: &mut Context<'_, Self>,
    ) {
        let pending =
            self.sends
                .start_generated(&send.thread_id, &send.text, send.attachment_count);
        self.sync_pending_sends(cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SLOW_SEND_AFTER).await;
            let _ = this.update(cx, |app, cx| {
                if app.sends.mark_slow(pending) {
                    app.sync_pending_sends(cx);
                }
            });
        })
        .detach();
        let generation = self.connection_gen;
        cx.spawn(async move |this, cx| {
            let GeneratedOutgoing {
                connection,
                thread_id,
                command,
                ..
            } = send;
            let dispatch = std::pin::pin!(connection.dispatch_command(command));
            let timeout = std::pin::pin!(cx.background_executor().timer(SEND_TIMEOUT));
            let outcome = match futures::future::select(dispatch, timeout).await {
                Either::Left((result, _)) => SendOutcome::of(result),
                Either::Right(_) => SendOutcome::Failed(format!(
                    "No answer from the server in {}s.",
                    SEND_TIMEOUT.as_secs()
                )),
            };
            let _ = this.update(cx, |app, cx| {
                app.sends.finish_generated(pending);
                app.sync_pending_sends(cx);
                let SendOutcome::Failed(message) = outcome else {
                    return;
                };
                eprintln!("send: dispatchCommand failed: {message}");
                if app.connection_gen == generation
                    && app.layout.selected_thread_id.as_deref() == Some(thread_id.as_str())
                {
                    app.chat
                        .update(cx, |chat, cx| chat.set_error(Some(message), cx));
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// One generated message send.
pub(super) struct GeneratedOutgoing {
    pub(super) connection: Connection,
    pub(super) thread_id: String,
    pub(super) text: String,
    pub(super) attachment_count: usize,
    pub(super) command: conn_contract::OrchestrationV2Command,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(state: OutboxState, created_at: i64) -> OutboxEntry {
        OutboxEntry {
            position: 1,
            scope: OutboxScope::new("a", "env"),
            thread_id: "t-1".to_owned(),
            command_id: "c".to_owned(),
            message_id: "m".to_owned(),
            text: "hello".to_owned(),
            files: Vec::new(),
            intent: SendIntent::Auto,
            state,
            dispatched: state != OutboxState::Pending,
            attempts: 0,
            error: (state == OutboxState::Rejected).then(|| "refused".to_owned()),
            retry_at: 0,
            created_at,
            updated_at: created_at,
        }
    }

    fn sends(entries: Vec<OutboxEntry>) -> PendingSends {
        PendingSends {
            entries,
            ..PendingSends::default()
        }
    }

    /// Without a device database file a typed message is not "saved" in memory: the send is
    /// refused, so the caller keeps the draft.
    #[test]
    fn without_a_device_database_a_send_is_refused_not_kept_in_memory() {
        let mut sends = PendingSends::default();
        let refused = sends.store("orbit:server-1").err().unwrap_or_default();
        assert!(
            refused.starts_with("Could not save the message on this device"),
            "{refused}"
        );
        assert!(sends.store.is_none());
    }

    #[test]
    fn a_saved_send_shows_at_once_offline_and_after_a_moment_online() {
        let sends = sends(vec![entry(OutboxState::Pending, 1_000)]);
        assert!(
            sends
                .presentation(Some("env"), "t-1", true, true, true, 1_100)
                .0
                .is_empty(),
            "fast online send on working thread stays hidden before SLOW_SEND_AFTER"
        );
        let (offline, offline_opt) =
            sends.presentation(Some("env"), "t-1", false, false, true, 1_100);
        assert!(
            offline_opt.is_empty(),
            "offline send never shows optimistically"
        );
        assert_eq!(offline.len(), 1, "offline send shows immediately in tray");
        assert_eq!(offline[0].status(), "Waiting for connection");
        assert!(offline[0].editable, "offline pending send remains editable");
        assert_eq!(
            sends
                .presentation(Some("env"), "t-1", true, true, true, 1_600)
                .0[0]
                .status(),
            "Sending…"
        );
        assert!(
            sends
                .presentation(Some("env"), "t-2", false, false, true, 1_100)
                .0
                .is_empty(),
            "another thread's tray stays empty"
        );
        assert!(
            sends
                .presentation(Some("other"), "t-1", false, false, true, 1_100)
                .0
                .is_empty(),
            "another environment's thread of the same id"
        );
    }

    #[test]
    fn each_state_reads_as_its_own_status_and_only_unsent_ones_can_change() {
        for (state, status, editable) in [
            (OutboxState::Retrying, "Retrying…", false),
            (OutboxState::Accepted, "Queued", false),
            (OutboxState::Rejected, "Not sent", true),
        ] {
            let (rows, optimistic) = sends(vec![entry(state, 0)]).presentation(
                Some("env"),
                "t-1",
                true,
                true,
                true,
                10_000,
            );
            assert!(
                optimistic.is_empty(),
                "working thread keeps {state:?} in tray"
            );
            assert_eq!(rows[0].status(), status, "{state:?}");
            assert_eq!(rows[0].editable, editable, "{state:?}");
        }
        let (failed, failed_opt) = sends(vec![entry(OutboxState::Rejected, 0)]).presentation(
            Some("env"),
            "t-1",
            true,
            false,
            true,
            0,
        );
        assert!(
            failed_opt.is_empty(),
            "rejected send never shows optimistically"
        );
        assert_eq!(failed[0].detail.as_deref(), Some("refused"));
    }

    #[test]
    fn a_message_being_dispatched_cannot_be_edited() {
        let mut sends = sends(vec![entry(OutboxState::Pending, 0)]);
        sends.delivering.insert("m".to_owned());
        assert!(
            !sends
                .presentation(Some("env"), "t-1", false, false, true, 0)
                .0[0]
                .editable,
            "in-flight dispatch cannot be edited"
        );
    }

    #[test]
    fn optimistic_sends_never_duplicate_in_tray_while_keeping_offline_retry_and_failure_controls() {
        // Connected, idle, at tail: Pending, Sending, and Accepted show optimistically ONLY, even
        // past SLOW_SEND_AFTER, so the same send never appears in both timeline and tray.
        for state in [
            OutboxState::Pending,
            OutboxState::Sending,
            OutboxState::Accepted,
        ] {
            for now in [100, 10_000] {
                let (rows, optimistic) = sends(vec![entry(state, 0)]).presentation(
                    Some("env"),
                    "t-1",
                    true,
                    false,
                    true,
                    now,
                );
                assert_eq!(
                    optimistic.len(),
                    1,
                    "{state:?} at t={now} should render an optimistic bubble"
                );
                assert!(
                    rows.is_empty(),
                    "{state:?} at t={now} must not duplicate in the tray"
                );
            }
        }

        // Offline, retrying, and rejected states drop the optimistic bubble and preserve full tray
        // status and edit/discard controls.
        let (offline_rows, offline_opt) = sends(vec![entry(OutboxState::Pending, 0)]).presentation(
            Some("env"),
            "t-1",
            false,
            false,
            true,
            0,
        );
        assert!(offline_opt.is_empty(), "offline hides optimistic bubble");
        assert_eq!(offline_rows.len(), 1, "offline shows tray row");
        assert_eq!(offline_rows[0].status(), "Waiting for connection");
        assert!(
            offline_rows[0].editable,
            "offline pending row stays editable"
        );

        let (retrying_rows, retrying_opt) = sends(vec![entry(OutboxState::Retrying, 0)])
            .presentation(Some("env"), "t-1", true, false, true, 10_000);
        assert!(retrying_opt.is_empty(), "retrying hides optimistic bubble");
        assert_eq!(retrying_rows.len(), 1, "retrying shows tray row");
        assert_eq!(retrying_rows[0].status(), "Retrying…");

        let (failed_rows, failed_opt) = sends(vec![entry(OutboxState::Rejected, 0)]).presentation(
            Some("env"),
            "t-1",
            true,
            false,
            true,
            0,
        );
        assert!(failed_opt.is_empty(), "rejected hides optimistic bubble");
        assert_eq!(failed_rows.len(), 1, "rejected shows tray row");
        assert_eq!(failed_rows[0].status(), "Not sent");
        assert!(
            failed_rows[0].editable,
            "rejected row keeps edit/discard controls"
        );
        assert_eq!(failed_rows[0].detail.as_deref(), Some("refused"));

        // A pending send queued behind a rejected entry must not leapfrog into the timeline.
        let mut behind = entry(OutboxState::Pending, 0);
        behind.position = 2;
        behind.message_id = "m2".to_owned();
        let (blocked_rows, blocked_opt) = sends(vec![entry(OutboxState::Rejected, 0), behind])
            .presentation(Some("env"), "t-1", true, false, true, 10_000);
        assert!(
            blocked_opt.is_empty(),
            "pending send behind a rejected entry stays out of optimistic timeline"
        );
        assert_eq!(blocked_rows.len(), 2, "both entries stay visible in tray");
        assert!(
            blocked_rows[1].editable,
            "blocked pending entry keeps edit controls"
        );

        // Non-tail, queued-intent, and attachment sends stay in the tray with no optimistic bubble.
        let (scrolled_rows, scrolled_opt) = sends(vec![entry(OutboxState::Accepted, 0)])
            .presentation(Some("env"), "t-1", true, false, false, 10_000);
        assert!(
            scrolled_opt.is_empty(),
            "scrolled-away send is not optimistic"
        );
        assert_eq!(
            scrolled_rows.len(),
            1,
            "scrolled-away accepted send shows in tray"
        );

        let mut queued = entry(OutboxState::Accepted, 0);
        queued.intent = SendIntent::Queue;
        let (queued_rows, queued_opt) =
            sends(vec![queued]).presentation(Some("env"), "t-1", true, false, true, 10_000);
        assert!(
            queued_opt.is_empty(),
            "queued-intent send is not optimistic"
        );
        assert_eq!(queued_rows.len(), 1, "queued-intent send shows in tray");

        let mut with_file = entry(OutboxState::Accepted, 0);
        with_file.files.push(OutboxFile::Local {
            path: "/tmp/a.png".to_owned(),
            name: "a.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: 12,
        });
        let (file_rows, file_opt) =
            sends(vec![with_file]).presentation(Some("env"), "t-1", true, false, true, 10_000);
        assert!(file_opt.is_empty(), "attachment send is not optimistic");
        assert_eq!(file_rows.len(), 1, "attachment send shows in tray");
    }
}
