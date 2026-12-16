//! Scoped recovery for pending question reconciliation and transient thread stream errors.

use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::{Context, Task};

use super::ConnApp;

/// Maximum wait for a targeted authoritative thread refresh before unlocking a pending question
/// card with an error so a stalled or offline server never locks the user out.
const QUESTION_RECONCILE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum automatic retries for an actively open thread whose `subscribeThread` stream ended
/// with a non-not-found error. Bounded so a permanently refusing server never loops.
const MAX_STREAM_ERROR_RETRIES: u8 = 3;

const STREAM_ERROR_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(3),
];

struct PendingQuestionReconcile {
    environment_key: Option<String>,
    entry_id: String,
    request_id: String,
    attempt: u64,
    ticket: u64,
    awaiting_snapshot: bool,
    ready: bool,
    _timeout: Task<()>,
}

struct StreamErrorRetry {
    attempts: u8,
    _task: Option<Task<()>>,
}

#[derive(Default)]
pub(super) struct QuestionRecovery {
    /// Active authoritative reconciliations keyed by `(owning_env, thread_id)`.
    reconciles: HashMap<(String, String), PendingQuestionReconcile>,
    next_ticket: u64,
    /// Bounded error-recovery retries for open thread streams keyed by `(owning_env, thread_id)`.
    stream_retries: HashMap<(String, String), StreamErrorRetry>,
}

impl ConnApp {
    /// Drops all pending question reconciliations and stream retries (e.g. on server switch).
    pub(super) fn reset_question_recovery(&mut self) {
        self.question_recovery.reconciles.clear();
        self.question_recovery.stream_retries.clear();
    }

    /// Triggers a targeted authoritative refresh for one pending question card, scoped strictly
    /// to its owning environment, thread and request ID. Never replays user answers.
    pub(super) fn reconcile_user_input(
        &mut self,
        environment_key: Option<String>,
        thread_id: String,
        entry_id: String,
        request_id: String,
        attempt: u64,
        cx: &mut Context<'_, Self>,
    ) {
        if self.layout.selected_thread_id.as_deref() != Some(thread_id.as_str()) {
            return;
        }
        let Some(env) = self.thread_env(&thread_id).map(str::to_owned) else {
            return;
        };
        let expected_key = self
            .context_server_url(self.linked_environment_of_thread(&thread_id))
            .map(str::to_owned);
        if environment_key != expected_key {
            return;
        }
        if !self.refresh_thread_in_env(&env, &thread_id) {
            self.chat.update(cx, |chat, cx| {
                chat.finish_user_input_reconcile(
                    environment_key.as_deref(),
                    &thread_id,
                    &entry_id,
                    &request_id,
                    attempt,
                    Some("Not connected. Try again.".to_owned()),
                    cx,
                );
            });
            return;
        }

        self.question_recovery.next_ticket = self.question_recovery.next_ticket.wrapping_add(1);
        let ticket = self.question_recovery.next_ticket;
        let key = (env, thread_id);
        let timeout_key = key.clone();
        let timeout = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(QUESTION_RECONCILE_TIMEOUT)
                .await;
            let _ = this.update(cx, |app, cx| {
                let stale = app
                    .question_recovery
                    .reconciles
                    .get(&timeout_key)
                    .is_none_or(|pending| pending.ticket != ticket);
                if stale {
                    return;
                }
                if let Some(pending) = app.question_recovery.reconciles.remove(&timeout_key) {
                    app.chat.update(cx, |chat, cx| {
                        chat.finish_user_input_reconcile(
                            pending.environment_key.as_deref(),
                            &timeout_key.1,
                            &pending.entry_id,
                            &pending.request_id,
                            pending.attempt,
                            Some("Could not confirm question status. Try again.".to_owned()),
                            cx,
                        );
                    });
                }
            });
        });

        self.question_recovery.reconciles.insert(
            key,
            PendingQuestionReconcile {
                environment_key,
                entry_id,
                request_id,
                attempt,
                ticket,
                awaiting_snapshot: true,
                ready: false,
                _timeout: timeout,
            },
        );
    }

    /// Notes a valid `Snapshot` or `Synchronized` item on the current stream generation for
    /// `(env, thread_id)`, clearing any stream error retry state and marking an in-flight
    /// question reconciliation ready to settle once `sync_chat` runs.
    pub(super) fn note_thread_stream_progress(
        &mut self,
        env: Option<&str>,
        thread_id: &str,
        is_snapshot: bool,
    ) {
        let Some(env) = env else {
            return;
        };
        if self.question_recovery.stream_retries.is_empty()
            && self.question_recovery.reconciles.is_empty()
        {
            return;
        }
        let key = (env.to_owned(), thread_id.to_owned());
        self.question_recovery.stream_retries.remove(&key);
        if let Some(pending) = self.question_recovery.reconciles.get_mut(&key) {
            if is_snapshot {
                pending.awaiting_snapshot = false;
                pending.ready = true;
            } else if !pending.awaiting_snapshot {
                pending.ready = true;
            }
        }
    }

    /// Finishes any question reconciliations whose authoritative snapshot has already been synced
    /// into [`ChatView`]. Must be called after [`Self::sync_chat`].
    pub(super) fn settle_question_reconciles(&mut self, cx: &mut Context<'_, Self>) {
        if self.question_recovery.reconciles.is_empty() {
            return;
        }
        let ready_keys: Vec<(String, String)> = self
            .question_recovery
            .reconciles
            .iter()
            .filter(|(_, pending)| pending.ready)
            .map(|(key, _)| key.clone())
            .collect();
        for key in ready_keys {
            if let Some(pending) = self.question_recovery.reconciles.remove(&key) {
                self.chat.update(cx, |chat, cx| {
                    chat.finish_user_input_reconcile(
                        pending.environment_key.as_deref(),
                        &key.1,
                        &pending.entry_id,
                        &pending.request_id,
                        pending.attempt,
                        None,
                        cx,
                    );
                });
            }
        }
    }

    /// Unlocks any pending question reconciliations waiting on `env` after its connection drops.
    pub(super) fn fail_question_reconciles_for_env(
        &mut self,
        env: Option<&str>,
        message: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(env) = env else {
            return;
        };
        let keys: Vec<(String, String)> = self
            .question_recovery
            .reconciles
            .keys()
            .filter(|(owner, _)| owner == env)
            .cloned()
            .collect();
        for key in keys {
            if let Some(pending) = self.question_recovery.reconciles.remove(&key) {
                self.chat.update(cx, |chat, cx| {
                    chat.finish_user_input_reconcile(
                        pending.environment_key.as_deref(),
                        &key.1,
                        &pending.entry_id,
                        &pending.request_id,
                        pending.attempt,
                        Some(message.to_owned()),
                        cx,
                    );
                });
            }
        }
    }

    /// Resets bounded stream-error retry counts for `env` when its connection comes back up.
    pub(super) fn clear_stream_retries_for_env(&mut self, env: Option<&str>) {
        let Some(env) = env else {
            return;
        };
        self.question_recovery
            .stream_retries
            .retain(|(owner, _), _| owner != env);
    }

    /// Drops recovery state for a thread that was deleted or forgotten.
    pub(super) fn clear_thread_recovery(
        &mut self,
        env: Option<&str>,
        thread_id: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(env) = env else {
            return;
        };
        let key = (env.to_owned(), thread_id.to_owned());
        self.question_recovery.stream_retries.remove(&key);
        if let Some(pending) = self.question_recovery.reconciles.remove(&key) {
            self.chat.update(cx, |chat, cx| {
                chat.finish_user_input_reconcile(
                    pending.environment_key.as_deref(),
                    thread_id,
                    &pending.entry_id,
                    &pending.request_id,
                    pending.attempt,
                    None,
                    cx,
                );
            });
        }
    }

    /// Handles a non-not-found `orchestration.subscribeThread` stream error for an active stream:
    /// unlocks any question reconciliation waiting on it and schedules a narrow, bounded backoff
    /// recovery for actively open threads so plain fallback does not stay dead until manual
    /// reconnect.
    pub(super) fn handle_thread_stream_error(
        &mut self,
        env: Option<&str>,
        thread_id: &str,
        generation: Option<u64>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(env) = env else {
            return;
        };
        let key = (env.to_owned(), thread_id.to_owned());
        if let Some(pending) = self.question_recovery.reconciles.remove(&key) {
            self.chat.update(cx, |chat, cx| {
                chat.finish_user_input_reconcile(
                    pending.environment_key.as_deref(),
                    thread_id,
                    &pending.entry_id,
                    &pending.request_id,
                    pending.attempt,
                    Some("Could not confirm question status. Try again.".to_owned()),
                    cx,
                );
            });
        }
        if !self.is_thread_open_in_env(env, thread_id) {
            return;
        }
        let attempts = self
            .question_recovery
            .stream_retries
            .get(&key)
            .map_or(0, |retry| retry.attempts);
        if attempts >= MAX_STREAM_ERROR_RETRIES {
            return;
        }
        let delay = STREAM_ERROR_RETRY_DELAYS[usize::from(attempts)];
        let next_attempt = attempts + 1;
        let conn_gen = self.connection_gen;
        let retry_env = env.to_owned();
        let retry_thread = thread_id.to_owned();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |app, _cx| {
                if app.connection_gen != conn_gen {
                    return;
                }
                let retry_key = (retry_env.clone(), retry_thread.clone());
                if app.thread_env(&retry_thread) != Some(retry_env.as_str())
                    || !app.is_thread_open_in_env(&retry_env, &retry_thread)
                    || !app.is_current_thread_generation(
                        Some(&retry_env),
                        &retry_thread,
                        generation,
                    )
                {
                    app.question_recovery.stream_retries.remove(&retry_key);
                    return;
                }
                if let Some(retry) = app.question_recovery.stream_retries.get_mut(&retry_key)
                    && retry.attempts == next_attempt
                {
                    retry._task = None;
                }
                app.resubscribe_thread_after_error(&retry_env, &retry_thread);
            });
        });
        self.question_recovery.stream_retries.insert(
            key,
            StreamErrorRetry {
                attempts: next_attempt,
                _task: Some(task),
            },
        );
    }
}
