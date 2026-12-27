//! Scoped recovery for pending question reconciliation and transient thread stream errors.

use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::{Context, Task};

use super::ConnMacApp;

/// Maximum wait for a targeted authoritative thread refresh before unlocking a pending question
/// card with an error so a stalled or offline server never locks the user out.
const QUESTION_RECONCILE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum automatic retries for an actively open thread whose `subscribeThread` stream ended
/// with a non-not-found error or hit a plain-fallback decode gap (`ThreadStale`). Bounded so a
/// permanently failing or malformed stream never loops.
const MAX_STREAM_ERROR_RETRIES: u8 = 3;

const STREAM_ERROR_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(3),
];

/// Backoff delays before each bounded stream retry, readable by tests that step virtual time
/// one retry at a time.
#[cfg(test)]
pub(super) const STREAM_ERROR_RETRY_DELAYS_FOR_TEST: [Duration; 3] = STREAM_ERROR_RETRY_DELAYS;

/// How long a recovered stream must stay healthy after `Synchronized` before its retry counter
/// resets without a reconnect or forget. Prevents repeated open-then-fail attempts from resetting
/// the retry budget on every `Snapshot`/`Synchronized`.
const STREAM_STABLE_RESET_DELAY: Duration = Duration::from_secs(30);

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
    /// True once the current attempt has errored or gone stale; cleared only when a retry fires.
    unhealthy: bool,
    /// True after a plain-fallback refresh until a fresh `Snapshot` arrives on the retried stream,
    /// so an older buffered `Synchronized` cannot arm the stability reset early.
    awaiting_snapshot: bool,
    /// Timer that clears the retry counter only after the recovered stream stays healthy for
    /// [`STREAM_STABLE_RESET_DELAY`]. Cancelled immediately on any error, stale event, reconnect,
    /// or forget.
    _stable_reset: Option<Task<()>>,
}

#[derive(Default)]
pub(super) struct QuestionRecovery {
    /// Active authoritative reconciliations keyed by `(owning_env, thread_id)`.
    reconciles: HashMap<(String, String), PendingQuestionReconcile>,
    next_ticket: u64,
    /// Bounded error-recovery retries for open thread streams keyed by `(owning_env, thread_id)`.
    stream_retries: HashMap<(String, String), StreamErrorRetry>,
}

#[cfg(test)]
impl ConnMacApp {
    /// Reads the bounded stream retry state for `(env, thread_id)` as
    /// `(attempts, task_pending, unhealthy)`, or `None` when no retry is tracked.
    pub(super) fn stream_retry_state_for_test(
        &self,
        env: &str,
        thread_id: &str,
    ) -> Option<(u8, bool, bool)> {
        self.question_recovery
            .stream_retries
            .get(&(env.to_owned(), thread_id.to_owned()))
            .map(|retry| (retry.attempts, retry._task.is_some(), retry.unhealthy))
    }
}

impl ConnMacApp {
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
    /// `(env, thread_id)`, marking an in-flight question reconciliation ready to settle once
    /// `sync_chat` runs and noting that a plain-fallback recovery snapshot has arrived.
    /// Does not delete stream retry counters here: repeated open-then-fail attempts must stay
    /// bounded until reconnect, forget, or a genuinely stable session.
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
        if is_snapshot
            && let Some(retry) = self.question_recovery.stream_retries.get_mut(&key)
            && retry._task.is_none()
            && !retry.unhealthy
        {
            retry.awaiting_snapshot = false;
        }
        if let Some(pending) = self.question_recovery.reconciles.get_mut(&key) {
            if is_snapshot {
                pending.awaiting_snapshot = false;
                pending.ready = true;
            } else if !pending.awaiting_snapshot {
                pending.ready = true;
            }
        }
    }

    /// Arms a stability timer after `Synchronized` so a recovered stream that stays healthy for
    /// [`STREAM_STABLE_RESET_DELAY`] without errors or `ThreadStale` resets its retry budget.
    pub(super) fn note_thread_stream_synchronized(
        &mut self,
        env: Option<&str>,
        thread_id: &str,
        generation: Option<u64>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(env) = env else {
            return;
        };
        if self.question_recovery.stream_retries.is_empty()
            || !self.is_current_thread_generation(Some(env), thread_id, generation)
        {
            return;
        }
        let key = (env.to_owned(), thread_id.to_owned());
        let Some(attempts) = self
            .question_recovery
            .stream_retries
            .get(&key)
            .filter(|retry| retry._task.is_none() && !retry.unhealthy && !retry.awaiting_snapshot)
            .map(|retry| retry.attempts)
        else {
            return;
        };
        let conn_gen = self.connection_gen;
        let reset_env = env.to_owned();
        let reset_thread = thread_id.to_owned();
        let stable_reset = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(STREAM_STABLE_RESET_DELAY)
                .await;
            let _ = this.update(cx, |app, _cx| {
                if app.connection_gen != conn_gen {
                    return;
                }
                if app.thread_env(&reset_thread) != Some(reset_env.as_str())
                    || !app.is_thread_open_in_env(&reset_env, &reset_thread)
                    || !app.is_current_thread_generation(
                        Some(&reset_env),
                        &reset_thread,
                        generation,
                    )
                {
                    return;
                }
                let reset_key = (reset_env, reset_thread);
                let should_clear = app
                    .question_recovery
                    .stream_retries
                    .get(&reset_key)
                    .is_some_and(|retry| {
                        retry.attempts == attempts && retry._task.is_none() && !retry.unhealthy
                    });
                if should_clear {
                    app.question_recovery.stream_retries.remove(&reset_key);
                }
            });
        });
        if let Some(retry) = self.question_recovery.stream_retries.get_mut(&key) {
            retry._stable_reset = Some(stable_reset);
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

    /// Drops stream-error retry state for one thread (e.g. when a deleted thread is forgotten).
    pub(super) fn clear_stream_retry_for_thread(&mut self, env: Option<&str>, thread_id: &str) {
        let Some(env) = env else {
            return;
        };
        self.question_recovery
            .stream_retries
            .remove(&(env.to_owned(), thread_id.to_owned()));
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
        if let Some(retry) = self.question_recovery.stream_retries.get_mut(&key) {
            retry.unhealthy = true;
            retry._stable_reset = None;
        }
        if !self.is_thread_open_in_env(env, thread_id) {
            return;
        }
        self.schedule_stream_recovery(env, thread_id, generation, false, cx);
    }

    /// Handles `ClientEvent::ThreadStale` on a plain (no-engine) thread stream: schedules bounded
    /// backoff refresh so a malformed item recovers without waiting for manual reconnect and
    /// without looping if malformed items keep arriving.
    pub(super) fn handle_plain_thread_stale(
        &mut self,
        env: Option<&str>,
        thread_id: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(env) = env else {
            return;
        };
        if self.has_engine_for_env(env) {
            return;
        }
        let key = (env.to_owned(), thread_id.to_owned());
        if let Some(retry) = self.question_recovery.stream_retries.get_mut(&key) {
            retry.unhealthy = true;
            retry._stable_reset = None;
        }
        if !self.is_thread_open_in_env(env, thread_id) {
            return;
        }
        self.schedule_stream_recovery(env, thread_id, None, true, cx);
    }

    fn schedule_stream_recovery(
        &mut self,
        env: &str,
        thread_id: &str,
        generation: Option<u64>,
        plain_only: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let key = (env.to_owned(), thread_id.to_owned());
        let attempts = if let Some(retry) = self.question_recovery.stream_retries.get(&key) {
            if retry._task.is_some() {
                return;
            }
            retry.attempts
        } else {
            0
        };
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
                    || (plain_only && app.has_engine_for_env(&retry_env))
                {
                    app.question_recovery.stream_retries.remove(&retry_key);
                    return;
                }
                let expects_snapshot = !app.has_engine_for_env(&retry_env);
                if let Some(retry) = app.question_recovery.stream_retries.get_mut(&retry_key)
                    && retry.attempts == next_attempt
                {
                    retry._task = None;
                    retry.unhealthy = false;
                    retry.awaiting_snapshot = expects_snapshot;
                    retry._stable_reset = None;
                }
                app.resubscribe_thread_after_error(&retry_env, &retry_thread);
            });
        });
        self.question_recovery.stream_retries.insert(
            key,
            StreamErrorRetry {
                attempts: next_attempt,
                _task: Some(task),
                unhealthy: true,
                awaiting_snapshot: false,
                _stable_reset: None,
            },
        );
    }
}
