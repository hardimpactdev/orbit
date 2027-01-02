//! Drives providers: opens a session per thread, starts turns, and turns `ProviderEvent`s into
//! domain events.
//!
//! Streamed assistant text goes through upstream's buffered delivery ([`crate::streaming`]): a
//! running assistant node is never stored, and a streaming message or turn item is stored only
//! at a Markdown boundary or after it was idle. What is stored stays in the log.

mod native_history;
pub(crate) mod voice_call;

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use conn_contract::{ProviderThread, ProviderTurnId, from_json, to_json};
use conn_provider::{
    EnsureThreadInput, InterruptInput, OpenSessionInput, ProviderEvent, ResumeThreadInput,
    RetryRestartLoadInput, RuntimePolicy, RuntimeRequestResponse, Session, SteerInput, SteerStatus,
    ThreadDisposition, TurnInput, TurnMessage, TurnStatus,
};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep_until},
};

use crate::commands::{Held, RunEnd, failure, finish_run_as, hold_queued, start_next_queued};
use crate::engine::Inner;
use crate::lock;
use crate::store::{Draft, Instance};
use crate::streaming::AssistantStreaming;

/// Where a thread works, or why its stored record names no usable directory.
type ResolvedDirectory = Result<crate::directory::ThreadDirectory, String>;

fn is_subagent(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent" || thread["delegatedFrom"].is_object()
}

/// A thread whose provider session is open.
pub(crate) struct LiveThread {
    session: Arc<dyn Session>,
    subagent: bool,
    /// Grok fixes the approval mode at process launch.
    grok_launch_mode: Option<conn_contract::RuntimeMode>,
    native_resume: bool,
    /// The provider instance the session belongs to. A run on another instance reopens.
    instance: String,
    state: Mutex<LiveState>,
    /// When the session last did anything; the idle reaper closes it after `idle_session`.
    /// Milliseconds by the engine's clock.
    last_used: Mutex<u64>,
    /// Ends the event pump. The pump holds this thread, whose session may hold the event
    /// sender, so a closed channel alone would never end it.
    closed: tokio::sync::Notify,
    /// Waiters for the pump to store the events already sent ([`Inner::events_stored`]); `None`
    /// once the pump ended.
    stored_waiters: Mutex<Option<Vec<oneshot::Sender<()>>>>,
    stored_wanted: tokio::sync::Notify,
    /// How the session's close ended, set before [`Self::closed`] is notified
    /// ([`Inner::close_session`]).
    release: Mutex<Option<conn_provider::Closed>>,
    /// Since when background work has kept this idle session open.
    held_since: Mutex<Option<u64>>,
    /// The provider session's id, for its provider threads.
    provider_session_id: String,
    /// The folder the session works in. Kept here: archiving deletes the session rows while a
    /// session a fresh run moved aside still runs (worktree cleanup must not remove it).
    pub(crate) cwd: Option<String>,
    /// For a thread bound to its own folder: the identity (device, inode) of the directory,
    /// read by `open_live` before the provider opened the session, whoever opened it (a turn,
    /// a pre-warm or a recovery). A folder renamed away and made again at the same path is
    /// another directory; the session does not continue there. `None` on a thread that is not
    /// bound, or when the identity could not be read: a bound thread's session without one
    /// never continues a turn.
    folder_identity: Option<(u64, u64)>,
    /// `backgroundTasksEndWithProcess`: releasing the session clears its threads' rosters.
    background_tasks_end_with_process: bool,
    /// The agent tools this session got; revoked when its process ends
    /// ([`crate::EngineHost::session_closed`]), kept for the thread while a shared process runs.
    tools: Option<crate::AgentTools>,
    /// What the session last loaded for this thread (`providerThreadLoadKey` in upstream's
    /// `ProviderSessionManager`): a turn start resumes the native thread when it differs.
    loaded_key: Mutex<Option<String>>,
}

#[cfg(test)]
impl LiveThread {
    pub(crate) fn hold_state_for_test(&self) -> impl Drop + '_ {
        lock(&self.state)
    }
}

/// At most this many closed sessions' tools are kept for a shared process; past it the
/// oldest-found entry is revoked. Far above the threads one container runs.
pub(crate) const MAX_KEPT_TOOLS: usize = 1024;

/// A closed session's agent tools, kept while the shared process that holds them runs.
pub(crate) struct KeptTools {
    /// The provider instance whose process holds them.
    pub(crate) instance: String,
    pub(crate) tools: crate::AgentTools,
}

#[derive(Default)]
struct LiveState {
    provider_thread: Option<ProviderThread>,
    active: Option<ActiveRun>,
    /// Provider turns whose work goes on after their terminal (`background_work.updated`).
    /// Bounded by [`MAX_BACKGROUND_TURNS`].
    background_turns: std::collections::HashSet<String>,
    /// Per-server identity and expiry for an MCP browser sign-in on this native session.
    mcp_sign_ins: std::collections::HashMap<String, (Arc<()>, u64)>,
    /// A voice call runs on the session, or is about to ([`voice_call`]).
    voice_call: bool,
    /// A voice call was on the session, so what was said may still come.
    had_voice_call: bool,
    /// `responseStreamingMode` of the run's project, read at each turn start, as upstream's
    /// `RunExecutionService` reads it per run.
    streaming_mode: crate::ResponseStreamingMode,
}

/// At most this many provider turns are tracked as having background work; a provider that
/// never clears them cannot grow the set without bound.
const MAX_BACKGROUND_TURNS: usize = 64;
/// How many waiting events the pump reads ahead for continuation requests: one channel's worth.
const LOOKAHEAD: usize = 256;

/// Coalesce successive output chunks in memory. Flush before the next kind of
/// event, a drain or a barrier, and after LOOKAHEAD chunks even on a busy stream.
#[derive(Default)]
struct OutputProgress {
    latest: std::collections::BTreeMap<(String, Option<String>), u64>,
    chunks: usize,
}

impl OutputProgress {
    fn observe(&mut self, thread: &str, command: Option<&str>, now: u64) {
        let at = self
            .latest
            .entry((thread.to_owned(), command.map(str::to_owned)))
            .or_default();
        *at = (*at).max(now);
        self.chunks += 1;
    }

    async fn flush(&mut self, inner: &Inner) {
        let batch = std::mem::take(self);
        if let Err(error) = inner
            .write(move |tx| {
                for ((thread, command), at) in batch.latest {
                    if let Some(item) = command
                        && !tx.command_is_work(&thread, &item)?
                    {
                        continue;
                    }
                    tx.record_work_progress(&thread, at)?;
                }
                Ok(())
            })
            .await
        {
            eprintln!("conn-engine: could not checkpoint command progress: {error}");
        }
    }
}

#[derive(Clone)]
struct ActiveRun {
    run_id: String,
    /// The run's ordinal, which its turn's terminal names.
    ordinal: u64,
    root_node_id: String,
    provider_turn_id: Option<ProviderTurnId>,
    /// The run's instance and model, while nothing gave their context size: the thread keeps
    /// the first one the provider reports.
    unsized_model: Option<(String, String)>,
}

impl LiveThread {
    pub(crate) fn touch(&self, now: u64) {
        *lock(&self.last_used) = now;
    }

    /// Reserve the callback window while the session is still in the live registry.
    pub(crate) fn hold_mcp_sign_in(&self, server: &str, begin: bool, now: u64) -> (Arc<()>, bool) {
        let mut state = lock(&self.state);
        state.mcp_sign_ins.retain(|_, (_, until)| *until > now);
        if !begin && let Some((token, _)) = state.mcp_sign_ins.get(server) {
            return (token.clone(), true);
        }
        let token = Arc::new(());
        state.mcp_sign_ins.insert(
            server.to_owned(),
            (token.clone(), now.saturating_add(600_000)),
        );
        (token, false)
    }

    pub(crate) fn release_mcp_sign_in(&self, server: &str, token: &Arc<()>) {
        let mut state = lock(&self.state);
        if state
            .mcp_sign_ins
            .get(server)
            .is_some_and(|(current, _)| Arc::ptr_eq(current, token))
        {
            state.mcp_sign_ins.remove(server);
        }
    }

    pub(crate) fn session(&self) -> &Arc<dyn Session> {
        &self.session
    }

    pub(crate) fn instance(&self) -> &str {
        &self.instance
    }

    /// The provider thread the session's next turn continues (after a rollback or a fork).
    pub(crate) fn set_provider_thread(&self, thread: ProviderThread) {
        lock(&self.state).provider_thread = Some(thread);
    }

    /// Idle: no run and no provider event for `idle`, and no background work, which holds the
    /// session at most `max_hold` past that (upstream's idle pin).
    pub(crate) fn idle_for(
        &self,
        now: u64,
        policy: crate::IdleTimeout,
        max_hold: Duration,
    ) -> bool {
        let Some(idle) = policy.duration(self.native_resume) else {
            return false;
        };
        let elapsed = |since: u64| Duration::from_millis(now.saturating_sub(since));
        let state = lock(&self.state);
        let has_sign_in = state.mcp_sign_ins.values().any(|(_, until)| *until > now);
        let active = state.active.is_some() || state.voice_call;
        drop(state);
        if active || has_sign_in || elapsed(*lock(&self.last_used)) < idle {
            return false;
        }
        let mut held = lock(&self.held_since);
        let reported = !lock(&self.state).background_turns.is_empty();
        let pending_runtime = self.session.has_pending_background_work();
        if !reported && !pending_runtime {
            *held = None;
            return true;
        }
        // Closing the process would kill work that ends with it, so only cap pins it would
        // survive (upstream #49438).
        if self.background_tasks_end_with_process {
            held.get_or_insert(now);
            return false;
        }
        elapsed(*held.get_or_insert(now)) >= max_hold
    }

    /// Work goes on after the session's last turn (`sessionHasBackgroundWork`).
    pub(crate) fn has_background_work(&self) -> bool {
        !lock(&self.state).background_turns.is_empty() || self.session.has_pending_background_work()
    }

    /// True if the session has an active turn or pending background work (must not be evicted
    /// as an idle pre-warmed standby).
    pub(crate) fn is_busy(&self) -> bool {
        let state = lock(&self.state);
        state.active.is_some()
            || state.voice_call
            || !state.background_turns.is_empty()
            || !state.mcp_sign_ins.is_empty()
            || self.session.has_pending_background_work()
    }

    fn active(&self) -> Option<ActiveRun> {
        lock(&self.state).active.clone()
    }
    fn take_active(&self) -> Option<ActiveRun> {
        lock(&self.state).active.take()
    }
    /// Whether someone waits for the pump to store what the session sent ([`Inner::stored`]).
    #[cfg(test)]
    pub(crate) fn has_stored_waiter(&self) -> bool {
        lock(&self.stored_waiters)
            .as_ref()
            .is_some_and(|waiters| !waiters.is_empty())
    }
}

/// Whether a `LiveReplay` continuation carries durable completion evidence (visible output,
/// command completions, or a provider notification) that warrants sending a prompt if its
/// originating live process exits before replay. Permission-only ACP wakes carry none.
pub(crate) fn continuation_has_evidence(message: &Value) -> bool {
    let origin = &message["providerContinuation"];
    if !origin["generation"].is_string() {
        return true;
    }
    origin["hasEvidence"].as_bool().unwrap_or(true)
        || origin["output"].as_str().is_some_and(|o| !o.is_empty())
        || origin["completions"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
}

/// A stored user message as every provider reads it: chips expanded into a context envelope,
/// citations expanded (`ProviderTurnStartService`, `ProviderTurnControlService.steer`), and
/// which parts of it the user did not type.
fn provider_text(message: &Value) -> (String, conn_provider::InjectedText) {
    let origin = &message["providerContinuation"];
    if origin["generation"].is_string() {
        let notice = &message["notification"];
        let text = message["text"].as_str().unwrap_or_default();
        let mut evidence = format!(
            "Background activity ({})",
            notice["outcome"].as_str().unwrap_or("updated")
        );
        if let Some(summary) = notice["summary"].as_str().filter(|s| *s != text) {
            evidence.push_str(&format!("\n{summary}"));
        }
        if origin["completions"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
        {
            evidence.push_str(&format!("\n{}", origin["completions"]));
        }
        let output = origin["output"].as_str().unwrap_or_default();
        if !output.is_empty() {
            evidence.push_str(&format!("\n{output}"));
        }
        if !output.starts_with(text)
            && !origin["completions"]
                .as_array()
                .is_some_and(|reports| reports.iter().any(|r| r["output"] == text))
        {
            evidence.push_str(&format!("\n{text}"));
        }
        return (evidence, conn_provider::InjectedText::default());
    }
    let records = message["context"]["records"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    crate::composer_context::project_for_provider(
        message["text"].as_str().unwrap_or_default(),
        records,
    )
}

/// What a turn start needs from the store.
struct TurnContext {
    thread: Value,
    run: Value,
    message: Value,
    cwd: Option<String>,
    /// The thread's own worktree, when the turn runs in it.
    worktree: Option<crate::ThreadWorktree>,
    /// The thread's own folder (`folderPath`), checked again before each use and never
    /// replaced, restored or created.
    folder: Option<String>,
    provider_thread: Option<Value>,
    /// The source to fork natively, on a fork's first turn.
    fork: Option<crate::fork::NativeFork>,
    /// The thread's delivered context handoffs, for what the native thread already holds.
    handoffs: Vec<Value>,
    /// The handoffs this run's turn delivers (`isPendingForRun`).
    ready: Vec<Value>,
    side_note: Option<Value>,
    /// The run starts a new provider conversation (`freshContext`).
    fresh: bool,
    recover_history: bool,
    /// The run goes back to the thread's own conversation past a scheduled fresh run's, so
    /// the session that holds the schedule's conversation is released first.
    leaves_side_conversation: bool,
}

enum StartError {
    /// The run ended before the provider took it (an interrupt or a delete).
    Abandoned,
    /// Shutdown cut off the start before the provider accepted the turn.
    ShuttingDown,
    Failed(String),
}

impl From<String> for StartError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

fn status_name(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Completed => "completed",
        TurnStatus::Interrupted => "interrupted",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Failed => "failed",
    }
}

/// Rank external fork/merge history the way upstream's `withRecoveryHandoff` does: old transfers
/// first, replacement history next, current-run transfers last.
fn insert_recovery_handoff(
    ready: &mut Vec<Value>,
    run_id: &str,
    handoff: Value,
    previous_provider_thread_id: Option<&str>,
) {
    ready.sort_by_key(|h| h["targetRunId"] == run_id);
    let before_current = ready
        .iter()
        .position(|h| h["targetRunId"] == run_id)
        .unwrap_or(ready.len());
    ready.insert(before_current, handoff);
    if let Some(previous_id) = previous_provider_thread_id {
        for h in ready {
            if h["toProviderThreadId"] == previous_id {
                h["toProviderThreadId"] =
                    json!(crate::merge_back::provisional_provider_thread(run_id));
            }
        }
    }
}

/// Builds the `"Recovered context"` handoff turn item (`ProviderTurnStartService.recoveryRecords`).
fn recovery_handoff_turn_item(
    tx: &crate::store::Tx<'_>,
    thread_id: &str,
    run: &Value,
    previous_provider: &Value,
    handoff: &Value,
    now: &str,
) -> crate::store::StoreResult<Value> {
    let run_id = run["id"].as_str().unwrap_or_default();
    let run_ordinal = run["ordinal"].as_u64().unwrap_or(1);
    let root_node_id = run["rootNodeId"].as_str().unwrap_or_default();
    let previous_selection = tx
        .entities(thread_id, "runs")?
        .into_iter()
        .filter(|candidate| {
            candidate["providerThreadId"] == previous_provider["id"]
                && candidate["ordinal"].as_u64().unwrap_or(0) < run_ordinal
                && !candidate["startedAt"].is_null()
        })
        .max_by_key(|candidate| candidate["ordinal"].as_u64().unwrap_or(0))
        .map(|candidate| candidate["modelSelection"].clone());
    let from_model_selections = match previous_selection {
        Some(selection) => json!([selection]),
        None => json!([]),
    };
    Ok(json!({
        "id": conn_support::ids::join_id("turn-item", &["run", run_id, "signal", "resume-fallback-handoff"]),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": root_node_id,
        "providerThreadId": previous_provider["id"],
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": run_ordinal * 1_000_000,
        "status": "completed",
        "title": "Recovered context",
        "startedAt": now,
        "completedAt": now,
        "updatedAt": now,
        "type": "handoff",
        "contextHandoffId": handoff["id"],
        "fromProviderThreadIds": handoff["fromProviderThreadIds"],
        "toProviderThreadId": handoff["toProviderThreadId"],
        "fromProviderInstanceIds": [previous_provider["providerInstanceId"]],
        "toProviderInstanceId": run["providerInstanceId"],
        "fromModelSelections": from_model_selections,
        "toModel": run["modelSelection"]["model"],
        "strategy": handoff["strategy"],
        "summary": handoff["summaryText"],
    }))
}

impl Inner {
    fn provider_start_error(&self, err: conn_provider::ProviderError) -> StartError {
        if self.shutting_down() {
            StartError::ShuttingDown
        } else {
            StartError::Failed(err.to_string())
        }
    }

    /// Runs a `provider-turn.start` effect. Returns [`EffectSettlement::LeaveUnsettled`] when
    /// shutdown interrupted an unaccepted start so the next start's `reconcile_after_process_loss`
    /// cancels the row and treats the prompt as unaccepted.
    pub(crate) async fn start_turn(
        self: Arc<Self>,
        thread_id: String,
        run_id: String,
    ) -> crate::engine::EffectSettlement {
        let result = Box::pin(self.try_start_turn(&thread_id, &run_id)).await;
        #[cfg(test)]
        {
            let pause = lock(&self.worker_hooks).start_result_pause.take();
            if let Some((paused, release)) = pause {
                let _ = paused.send(());
                let _ = release.await;
            }
        }
        // One write decides, under the store lock, whether Stop got here first: a Stop that
        // commits later sees the start accepted and interrupts the provider turn instead.
        let accepted = result.is_ok();
        let (tid, rid) = (thread_id.clone(), run_id.clone());
        // Before anything else can start on the thread.
        if matches!(&result, Err(e) if !matches!(e, StartError::ShuttingDown)) {
            self.refuse_voice_run(&thread_id, &run_id).await;
        }
        let abandoned = self
            .write(move |tx| {
                let abandoned = tx.start_abandoned(&rid, true);
                if accepted && !abandoned {
                    tx.accept_start(&tid, &rid)?;
                }
                Ok(abandoned)
            })
            .await
            .unwrap_or_else(|e| {
                eprintln!("conn-engine: could not record a turn start: {e}");
                false
            });
        if abandoned {
            self.after_abandoned_start(&thread_id, &run_id, accepted)
                .await;
            return crate::engine::EffectSettlement::Settle(Ok(()));
        }
        match result {
            Ok(()) | Err(StartError::Abandoned) => {}
            // Shutdown cut off a start before the provider accepted it: leave both the run and its
            // outbox row for restart recovery without failing the run or falsely settling acceptance.
            Err(StartError::ShuttingDown) => {
                return crate::engine::EffectSettlement::LeaveUnsettled;
            }
            Err(StartError::Failed(message)) => {
                if let Some(live) = self.live_thread(&thread_id) {
                    live.take_active();
                    // A failed start can leave its native thread gone (Claude rejecting a
                    // resume), so the next start asks the provider to resume it again (upstream's
                    // `forgetProviderThreadLoaded`).
                    *lock(&live.loaded_key) = None;
                }
                self.end_run(
                    &thread_id,
                    &run_id,
                    "failed",
                    Some(failure("provider_error", &message, None).into()),
                    None,
                    RunEnd::Settled,
                )
                .await;
            }
        }
        crate::engine::EffectSettlement::Settle(Ok(()))
    }

    /// `AbandonStart`: Stop ended the run before the provider accepted its turn. The live
    /// session stops sending the run's events to it and gets `abandon_turn_start`, as upstream's
    /// worker interrupts the running start; the start's own effect cleans up after it.
    pub(crate) async fn abandon_start(&self, thread_id: &str, run_id: &str) {
        let Some(live) = self.live_thread(thread_id) else {
            return;
        };
        {
            let mut state = lock(&live.state);
            if state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
                state.active = None;
            }
        }
        live.session
            .abandon_turn_start(conn_provider::AbandonTurnStartInput {
                thread_id: thread_id.into(),
                run_id: run_id.into(),
            })
            .await;
        // Its start may never have begun. A turn the run took already is interrupted instead.
        self.refuse_voice_run(thread_id, run_id).await;
    }

    /// The start of a run Stop ended returned. A turn the provider accepted anyway gets
    /// `interrupt_turn`, as upstream interrupts a provider turn that starts after Stop
    /// (`RunExecutionService`, `shouldStartProviderTurn`). The turn observer hears of the end
    /// when it heard of the start.
    async fn after_abandoned_start(
        self: &Arc<Self>,
        thread_id: &str,
        run_id: &str,
        accepted: bool,
    ) {
        if accepted {
            self.events_stored(thread_id).await;
        }
        let live = self.live_thread(thread_id);
        if let Some(live) = &live {
            let mut state = lock(&live.state);
            if state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
                state.active = None;
            }
        }
        if accepted && let Some(live) = live {
            let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
            let reported = self
                .db(move |store| -> Result<Option<(Value, Value)>, String> {
                    let tx = store.tx()?;
                    let found = (|| {
                        let Some(run) = tx.entity(&tid, "runs", &rid)? else {
                            return Ok(None);
                        };
                        let turn = tx
                            .entities(&tid, "providerTurns")?
                            .into_iter()
                            .filter(|t| {
                                t["runAttemptId"] == run["activeAttemptId"]
                                    && t["status"] == "running"
                            })
                            .max_by_key(|t| t["ordinal"].as_u64().unwrap_or(0));
                        let Some(turn) = turn else { return Ok(None) };
                        let thread = tx
                            .entities(&tid, "providerThreads")?
                            .into_iter()
                            .find(|pt| pt["id"] == turn["providerThreadId"]);
                        Ok(thread.map(|pt| (pt, turn)))
                    })();
                    tx.rollback();
                    found
                })
                .await
                .ok()
                .flatten();
            if let Some((provider_thread, turn)) = reported
                && let (Ok(provider_thread), Ok(provider_turn_id)) =
                    (from_json(provider_thread), from_json(turn["id"].clone()))
                && let Err(e) = live
                    .session
                    .interrupt_turn(InterruptInput {
                        provider_thread,
                        provider_turn_id,
                    })
                    .await
            {
                eprintln!("conn-engine: could not interrupt a turn that started after Stop: {e}");
            }
        }
        if let Some(observer) = &self.observer {
            self.observe_end(observer.clone(), thread_id.to_owned(), run_id.to_owned())
                .await;
        }
    }

    /// Waits until the thread's event pump stored every event its session had sent when this
    /// was called. Upstream's adapters run ahead of its store, and a capture there completes the run
    /// after the events already sent (`claude_background_subagent_after_root`). It never
    /// waits for an event not sent yet.
    pub(crate) async fn events_stored(&self, thread_id: &str) {
        let Some(live) = self.live_thread(thread_id) else {
            return;
        };
        self.stored(&live).await;
    }

    /// Waits until `live`'s pump stored the events already sent.
    async fn stored(&self, live: &LiveThread) {
        let (done, stored) = oneshot::channel();
        // A pump that ended stores nothing more, and one that ends drops the sender.
        match &mut *lock(&live.stored_waiters) {
            Some(waiters) => waiters.push(done),
            None => return,
        }
        live.stored_wanted.notify_one();
        let _ = stored.await;
    }

    pub(crate) fn live_thread(&self, thread_id: &str) -> Option<Arc<LiveThread>> {
        lock(&self.live).get(thread_id).cloned()
    }

    async fn end_run(
        self: &Arc<Self>,
        thread_id: &str,
        run_id: &str,
        status: &'static str,
        failure: Option<RunFailure>,
        stop_reason: Option<String>,
        end: RunEnd,
    ) {
        let (thread, run) = (thread_id.to_owned(), run_id.to_owned());
        let (thread_id, run_id) = (thread_id.to_owned(), run_id.to_owned());
        let held_on_failure = failure
            .as_ref()
            .is_some_and(|f| crate::commands::failure_holds_queue(&f.detail));
        let checkpointing = self.checkpoints.is_some();
        let next = self
            .write(move |tx| {
                // A run with a checkpoint scope is captured first (`checkpoint.capture`): a
                // completed one waits, and what follows its end runs after the capture.
                let captured = checkpointing
                    && matches!(status, "completed" | "interrupted" | "cancelled")
                    && tx
                        .entity(&thread_id, "runs", &run_id)?
                        .and_then(|run| run["rootNodeId"].as_str().map(str::to_owned))
                        .map(|root| tx.entity(&thread_id, "nodes", &root))
                        .transpose()?
                        .flatten()
                        .is_some_and(|node| node["checkpointScopeId"].is_string());
                let persisted = if captured && status == "completed" {
                    "waiting"
                } else {
                    status
                };
                let mut unread_steers = Vec::new();
                let now = tx.now().to_owned();
                for mut item in tx.entities_where(&thread_id, "turnItems", "runId", &run_id)? {
                    // Claude cancels unread steers before it reports a failed turn.
                    if is_steer_item(&item)
                        && (item["status"] == "pending"
                            || (status == "failed" && item["status"] == "cancelled"))
                    {
                        if matches!(status, "completed" | "failed") {
                            if let Some(message_id) = item["messageId"].as_str() {
                                let ordinal = item["ordinal"].as_u64().unwrap_or(u64::MAX);
                                unread_steers.push((ordinal, message_id.to_owned()));
                            }
                        } else if matches!(status, "interrupted" | "cancelled") {
                            item["status"] = json!("cancelled");
                            item["completedAt"] = json!(now);
                            item["updatedAt"] = json!(now);
                            let node = item["nodeId"].as_str().map(str::to_owned);
                            tx.append(
                                Draft::new(&thread_id, "turn-item.updated", item)
                                    .run(Some(&run_id))
                                    .node(node.as_deref()),
                            )?;
                        }
                    }
                }
                unread_steers.sort_unstable();
                // Queue unread wakes while the failing run still owns the turn. They then
                // participate in the same provider hold and queue selection as other work.
                let mut effects = vec![];
                if status == "failed"
                    && !unread_steers.is_empty()
                    && tx
                        .entity(&thread_id, "runs", &run_id)?
                        .is_some_and(|run| crate::commands::is_active(&run))
                {
                    effects.extend(requeue_unread_steers(
                        tx,
                        &thread_id,
                        &run_id,
                        &unread_steers,
                        status,
                    )?);
                }
                let ended = finish_run_as(
                    tx,
                    &thread_id,
                    &run_id,
                    status,
                    persisted,
                    failure,
                    stop_reason.as_deref(),
                    crate::commands::IdleWrite::TurnEnd,
                    end,
                )?;
                if ended
                    && status == "completed"
                    && let Some(reason) = &stop_reason
                {
                    crate::commands::write_provider_stop_reason(tx, &thread_id, &run_id, reason)?;
                }
                // A failure holds the queue, so queued messages do not hit the same wall. A
                // late end of a run that already ended (a start failing after Force stop)
                // holds nothing.
                // Only work that would run on the failed provider is held (`providerFailed`
                // compares the failed run's instance with the next run's).
                if held_on_failure
                    && ended
                    && crate::commands::next_runs_on_failed_provider(tx, &thread_id, &run_id)?
                {
                    hold_queued(tx, &thread_id, Held::ExceptBufferedWakes)?;
                }
                // `checkpoint.capture` waits in the thread's lane, as upstream's effect: a rollback
                // admitted meanwhile runs after it and sees the run completed. The capture ends
                // the run's end.
                if captured {
                    effects.push(crate::commands::Effect::CaptureCheckpoint {
                        thread_id: thread_id.clone(),
                        run_id: run_id.clone(),
                    });
                    // A stopped run is over now, so the next message can start its run before
                    // the capture ends: a settled thread's sessions close ahead of that start.
                    effects.extend(crate::families::close_settled(tx, &thread_id)?);
                } else {
                    effects.extend(crate::families::on_run_end(tx, &thread_id, &run_id)?);
                    if status == "completed" {
                        crate::commands::release_unattended_holds(tx, &thread_id, &run_id)?;
                    }
                    effects.extend(start_next_queued(tx, &thread_id, None)?);
                }
                if ended && status == "completed" {
                    effects.extend(requeue_unread_steers(
                        tx,
                        &thread_id,
                        &run_id,
                        &unread_steers,
                        status,
                    )?);
                }
                tx.enqueue(None, &effects)?;
                Ok(captured)
            })
            .await;
        match next {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => eprintln!("conn-engine: could not end run: {e}"),
        }
        if let Some(observer) = &self.observer {
            self.observe_end(observer.clone(), thread, run).await;
        }
    }

    /// A terminal whose native thread cannot take another turn leaves the provider thread
    /// `error` (`finalProviderThreadStatus`).
    async fn mark_thread_broken(&self, thread_id: &str, run_id: &str) {
        let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
        let result = self
            .write(move |tx| match tx.entity(&tid, "runs", &rid)? {
                Some(run) => crate::commands::settle_provider_thread(
                    tx,
                    &tid,
                    &run,
                    "error",
                    crate::commands::IdleWrite::TurnEnd,
                ),
                None => Ok(()),
            })
            .await;
        if let Err(e) = result {
            eprintln!("conn-engine: could not mark a provider thread broken: {e}");
        }
    }

    /// Default grace period before tearing down idle pre-warmed sessions after all clients leave.
    const DEFAULT_WARM_IDLE_GRACE: Duration = Duration::from_secs(180);

    fn warm_pool_enabled() -> bool {
        std::env::var_os("CONN_WARM_POOL").is_none_or(|v| v != "0")
    }

    fn warm_idle_grace() -> Duration {
        std::env::var("CONN_WARM_POOL_IDLE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(Self::DEFAULT_WARM_IDLE_GRACE)
    }

    /// Handles transitions between 0 and >0 connected Conn clients (`WarmPool` lifecycle).
    pub(crate) fn on_client_presence_changed(self: &Arc<Self>, present: bool) {
        let generation = self.warm_generation.fetch_add(1, Ordering::AcqRel) + 1;
        if self.shutting_down() {
            return;
        }
        self.providers.set_client_presence(present);
        if !present {
            let inner = Arc::clone(self);
            let grace = Self::warm_idle_grace();
            tokio::spawn(async move {
                if !grace.is_zero() {
                    tokio::time::sleep(grace).await;
                }
                if inner.warm_generation.load(Ordering::Acquire) != generation
                    || inner.connected_clients.load(Ordering::Acquire) > 0
                {
                    return;
                }
                let idle_thread = lock(&inner.warm_thread).take();
                if let Some(tid) = idle_thread
                    && inner.live_thread(&tid).is_some_and(|live| !live.is_busy())
                {
                    inner.close_session(&tid).await;
                }
            });
        }
    }

    /// Waits for any in-flight pre-warm open for `thread_id` so a turn adopts it directly.
    pub(crate) async fn wait_for_prewarm(&self, thread_id: &str) {
        let notify = lock(&self.warm_inflight).get(thread_id).cloned();
        if let Some(notify) = notify {
            notify.notified().await;
        }
    }

    /// Lazily pre-warms at most one standby lazy-open ACP (`antigravity`) session when a client
    /// opens a foreground thread (`acceptLivePreviews: true`), so hitting Enter skips process
    /// spawn + `initialize` + `authenticate`.
    pub(crate) fn maybe_prewarm_thread(self: &Arc<Self>, thread_id: String) {
        if !Self::warm_pool_enabled()
            || self.shutting_down()
            || self.connected_clients.load(Ordering::Acquire) == 0
            || self.live_thread(&thread_id).is_some()
        {
            return;
        }
        {
            let mut inflight = lock(&self.warm_inflight);
            if inflight.contains_key(&thread_id) {
                return;
            }
            inflight.insert(thread_id.clone(), Arc::new(tokio::sync::Notify::new()));
        }
        let expected_gen = self.warm_generation.fetch_add(1, Ordering::AcqRel) + 1;
        struct InflightGuard {
            inner: Arc<Inner>,
            thread_id: String,
        }
        impl Drop for InflightGuard {
            fn drop(&mut self) {
                if let Some(notify) = lock(&self.inner.warm_inflight).remove(&self.thread_id) {
                    notify.notify_waiters();
                }
            }
        }
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let _guard = InflightGuard {
                inner: Arc::clone(&inner),
                thread_id: thread_id.clone(),
            };
            if inner.shutting_down()
                || inner.connected_clients.load(Ordering::Acquire) == 0
                || inner.warm_generation.load(Ordering::Acquire) != expected_gen
                || inner.live_thread(&thread_id).is_some()
            {
                return;
            }
            let tid = thread_id.clone();
            let loaded = inner
                .read(
                    move |store| -> Result<Option<(Value, ResolvedDirectory)>, String> {
                        let Some(thread) = store.thread_record(&tid)? else {
                            return Ok(None);
                        };
                        // A bound thread pre-warms in its own folder: no project row is read.
                        let dir = crate::directory::resolve_with(&thread, |pid| {
                            Ok::<_, String>(
                                store
                                    .project(pid)?
                                    .and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned)),
                            )
                        })?;
                        Ok(Some((thread, dir)))
                    },
                )
                .await;
            let Ok(Some((thread, dir))) = loaded else {
                return;
            };
            if !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null() {
                return;
            }
            let instance = thread["modelSelection"]["instanceId"]
                .as_str()
                .or_else(|| thread["providerInstanceId"].as_str())
                .unwrap_or_default()
                .to_owned();
            if instance.is_empty() {
                return;
            }
            let Some(provider) = inner.providers.resolve(&instance) else {
                return;
            };
            // Only pre-warm providers whose `open_session` is lazy (no wasted `session/new`).
            if provider.driver() != "antigravity" {
                return;
            }
            let project_id = thread["projectId"].as_str();
            if let Some(host) = &inner.host
                && !host.provider_instance_enabled(project_id, &instance)
            {
                return;
            }
            let Ok(model_selection) =
                from_json::<conn_contract::ModelSelection>(thread["modelSelection"].clone())
            else {
                return;
            };
            let Ok(dir) = dir else {
                return;
            };
            if let crate::directory::ThreadDirectory::Folder(path) = &dir
                && crate::directory::verify_folder_async(path.clone())
                    .await
                    .is_err()
            {
                return;
            }
            let cwd = dir.cwd().map(str::to_owned);
            let mut runtime_policy: RuntimePolicy = match from_json(json!({
                "runtimeMode": thread["runtimeMode"],
                "interactionMode": thread["interactionMode"],
                "cwd": cwd,
            })) {
                Ok(p) => p,
                Err(_) => return,
            };
            if let Some(policy) = &inner.policy_override {
                policy.apply(&mut runtime_policy);
            }
            runtime_policy.bind_task_review(&thread_id);
            // Enforce hard cap = 1 standby warm session: evict any previous idle warm thread.
            let previous_warm = {
                let mut warm = lock(&inner.warm_thread);
                warm.take().filter(|prev| prev != &thread_id)
            };
            if let Some(prev) = previous_warm
                && inner.live_thread(&prev).is_some_and(|live| !live.is_busy())
            {
                inner.close_session(&prev).await;
            }
            if inner.shutting_down()
                || inner.connected_clients.load(Ordering::Acquire) == 0
                || inner.warm_generation.load(Ordering::Acquire) != expected_gen
                || inner.live_thread(&thread_id).is_some()
            {
                return;
            }
            let session_id = format!("provider-session:{thread_id}:warm");
            if let Ok(Some(live)) = inner
                .open_live(
                    &thread_id,
                    &instance,
                    &session_id,
                    &model_selection,
                    &runtime_policy,
                )
                .await
            {
                let (keep, superseded) = {
                    let mut warm = lock(&inner.warm_thread);
                    let still_valid = !inner.shutting_down()
                        && inner.connected_clients.load(Ordering::Acquire) > 0
                        && inner.warm_generation.load(Ordering::Acquire) == expected_gen;
                    if still_valid {
                        let prev = warm.replace(thread_id.clone()).filter(|p| p != &thread_id);
                        (true, prev)
                    } else {
                        (false, None)
                    }
                };
                if !keep {
                    if !live.is_busy() {
                        inner.close_session(&thread_id).await;
                    }
                } else if let Some(prev) = superseded
                    && inner.live_thread(&prev).is_some_and(|l| !l.is_busy())
                {
                    inner.close_session(&prev).await;
                }
            }
        });
    }

    /// Opens a provider session for the thread on `instance` and makes it the thread's live
    /// one. `None`: shutdown began, or another session for the thread won the race.
    pub(crate) async fn open_live(
        self: &Arc<Self>,
        thread_id: &str,
        instance: &str,
        session_id: &str,
        model_selection: &conn_contract::ModelSelection,
        runtime_policy: &RuntimePolicy,
    ) -> Result<Option<Arc<LiveThread>>, String> {
        // Serialize the credential grant with attachment. A run may have loaded its context
        // before the peer attached this thread.
        let grant = self.lock_thread(thread_id).await;
        let id = thread_id.to_owned();
        let thread = self
            .read(move |store| store.thread_record(&id))
            .await?
            .ok_or_else(|| format!("Thread {thread_id} does not exist."))?;
        let subagent = is_subagent(&thread);
        // Only a run that names no instance may go to the one configured provider.
        let provider = self.providers.resolve(instance).ok_or_else(|| {
            format!("No provider instance `{instance}` is configured on this server.")
        })?;
        if conn_provider::task_review(thread_id)
            && (!conn_provider::review_driver(provider.driver())
                || !crate::directory::is_bound(&thread))
        {
            return Err(
                "Select a provider supporting read-only task review in the task checkout.".into(),
            );
        }
        let instance_id = provider.instance_id().as_str().to_owned();
        let mut reused = false;
        let tools = self.host.as_ref().and_then(|host| {
            let session = crate::AgentSession {
                thread_id: thread_id.to_owned(),
                project_id: thread
                    .get("projectId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                provider_instance_id: provider.instance_id().as_str().to_owned(),
                subagent,
            };
            // Upstream's `prepareMcpSession`: a credential the shared process still holds is reused
            // when it still fits the session; otherwise it is revoked and a new one issued.
            let kept = lock(&self.kept_tools).remove(thread_id);
            if let Some(kept) = kept {
                if kept.instance == instance_id && host.agent_tools_fit(&session, &kept.tools.key) {
                    reused = true;
                    return Some(kept.tools);
                }
                host.session_closed(&kept.tools.key);
            }
            host.agent_tools(session)
        });
        drop(grant);
        // The bound folder's identity, before the provider opens a session in it. It may yield
        // here: the rule against yielding starts when `open_session` returns. A folder replaced
        // after this read leaves the session with the older identity, so the next turn reopens.
        let folder_identity = match crate::directory::resolve(&thread, None) {
            Ok(crate::directory::ThreadDirectory::Folder(path)) => {
                crate::directory::folder_identity_async(path).await
            }
            _ => None,
        };
        // A scope answers only for the session that launched it (upstream's `agentScope.clear`).
        conn_provider_support::agent_scope::current()
            .clear(thread_id)
            .await;
        let opened = match provider
            .open_session(OpenSessionInput {
                thread_id: thread_id.into(),
                provider_session_id: session_id.into(),
                model_selection: model_selection.clone(),
                runtime_policy: runtime_policy.clone(),
                resume_from_session: None,
                mcp_servers: tools
                    .as_ref()
                    .map(|tools| tools.servers.clone())
                    .unwrap_or_default(),
                host: self.host.as_ref().and_then(|host| {
                    host.provider_host(crate::AgentSession {
                        thread_id: thread_id.to_owned(),
                        project_id: thread
                            .get("projectId")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        provider_instance_id: provider.instance_id().as_str().to_owned(),
                        subagent,
                    })
                }),
            })
            .await
        {
            Ok(opened) => opened,
            Err(_) if self.shutting_down() => {
                self.unused_tools(thread_id, &instance_id, tools, reused);
                return Ok(None);
            }
            Err(e) => {
                self.unused_tools(thread_id, &instance_id, tools, reused);
                return Err(e.to_string());
            }
        };
        let session: Arc<dyn Session> = Arc::from(opened.session);
        // Only a thread with Conn's tools can have delegated work to wait for.
        if tools.is_some() {
            let inner = Arc::downgrade(self);
            let thread_id = thread_id.to_owned();
            session.set_goal_stop_check(Arc::new(move || {
                let inner = inner.clone();
                let tid = thread_id.clone();
                Box::pin(async move {
                    let Some(inner) = inner.upgrade() else {
                        return false;
                    };
                    inner
                        .db(move |store| -> Result<bool, String> {
                            let tx = store.tx()?;
                            crate::families::delegated_task_will_wake(&tx, &tid)
                        })
                        .await
                        .unwrap_or(false)
                })
            }));
        }
        let provider_session = to_json(&opened.provider_session);
        // `open_session` must not yield before the session is in
        // `live`: on the one runtime thread, nothing else can then open a session for
        // this thread or begin shutdown in between. Check again anyway, so a provider
        // that does yield never leaks a session or overwrites one.
        let raced = self.live_thread(thread_id);
        if raced.is_some() || self.shutting_down() {
            self.unused_tools(thread_id, &instance_id, tools, reused);
            session.close().await;
            match raced {
                Some(live) if !self.shutting_down() && live.instance == instance => Ok(Some(live)),
                _ => Ok(None),
            }
        } else {
            let live = Arc::new(LiveThread {
                session,
                subagent,
                grok_launch_mode: (provider.driver() == "grok")
                    .then_some(runtime_policy.runtime_mode),
                native_resume: provider_session["capabilities"]["turns"]["supportsNativeResume"]
                    == true,
                instance: instance.to_owned(),
                state: Mutex::new(LiveState::default()),
                last_used: Mutex::new(self.clock.now_millis()),
                closed: tokio::sync::Notify::new(),
                stored_waiters: Mutex::new(Some(Vec::new())),
                stored_wanted: tokio::sync::Notify::new(),
                release: Mutex::new(None),
                held_since: Mutex::new(None),
                provider_session_id: provider_session["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                cwd: provider_session["cwd"].as_str().map(str::to_owned),
                folder_identity,
                background_tasks_end_with_process: opened.background_tasks_end_with_process,
                tools,
                loaded_key: Mutex::new(None),
            });
            lock(&self.live).insert(thread_id.to_owned(), live.clone());
            // The session's row, from `open_session` (upstream: the runtime's
            // `providerSession`), before any of its events.
            let tid = thread_id.to_owned();
            self.write(move |tx| {
                tx.append(
                    Draft::new(&tid, "provider-session.updated", provider_session)
                        .payload_instance(),
                )
            })
            .await?;
            tokio::spawn(
                self.clone()
                    .pump(thread_id.to_owned(), live.clone(), opened.events),
            );
            Ok(Some(live))
        }
    }

    /// Upstream's `restoreMissingWorktree` then `ProviderWorkspaceMissingError`, under the lease the
    /// turn holds: a worktree folder that is gone, or that cleanup left only `node_modules` in,
    /// gets its branch back; a folder that is still no directory fails the turn, naming it,
    /// before a session starts in it.
    async fn ensure_worktree(&self, worktree: crate::ThreadWorktree) -> Result<(), StartError> {
        let path = std::path::PathBuf::from(&worktree.worktree_path);
        if conn_vcs::worktree::needs_checkout(&path).await
            && let Some(host) = &self.host
        {
            host.restore_worktree(worktree).await;
        }
        let folder = path.clone();
        if tokio::task::spawn_blocking(move || folder.is_dir())
            .await
            .unwrap_or(false)
        {
            return Ok(());
        }
        Err(StartError::Failed(format!(
            "This thread's workspace folder no longer exists or is not a directory: {}. \
             Restore the folder at this path before retrying.",
            path.display()
        )))
    }

    async fn try_start_turn(
        self: &Arc<Self>,
        thread_id: &str,
        run_id: &str,
    ) -> Result<(), StartError> {
        if self.shutting_down() {
            return Err(StartError::ShuttingDown);
        }
        let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
        let context = self
            .db(move |store| -> Result<Option<TurnContext>, String> {
                let tx = store.tx()?;
                let context = (|| {
                    let Some(thread) = tx.thread(&tid)? else {
                        return Ok(None);
                    };
                    let Some(run) = tx.entity(&tid, "runs", &rid)? else {
                        return Ok(None);
                    };
                    let message_id = run["userMessageId"].as_str().unwrap_or_default();
                    let message = tx
                        .entity(&tid, "messages", message_id)?
                        .unwrap_or(Value::Null);
                    // The one resolver: a malformed or conflicting binding fails the turn here,
                    // before any provider or folder work. A bound thread reads no project row.
                    let directory = crate::directory::resolve_with(&thread, |pid| {
                        Ok::<_, String>(
                            tx.project(pid)?
                                .and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned)),
                        )
                    })??;
                    let cwd = directory.cwd().map(str::to_owned);
                    let folder = directory.folder().map(str::to_owned);
                    let worktree = match directory {
                        crate::directory::ThreadDirectory::Worktree(worktree) => Some(worktree),
                        _ => None,
                    };
                    let instance = run["providerInstanceId"].as_str().unwrap_or_default();
                    let same_instance =
                        |pt: &Value| pt["providerInstanceId"].as_str() == Some(instance);
                    // Never resume a provider thread of another instance. Without an active one
                    // of this instance, take its newest root thread (`rootProviderThreadsForProvider`).
                    let fresh = run["freshContext"] == true;
                    let active = match thread["activeProviderThreadId"].as_str() {
                        Some(id) => tx
                            .entity(&tid, "providerThreads", id)?
                            .filter(|pt| same_instance(pt)),
                        None => None,
                    };
                    // A wake acts on the active session; a message continues the conversation,
                    // past a scheduled fresh run's side conversation (`dispatchProviderThread`).
                    let wake = message["notification"].is_object()
                        || crate::commands::is_delegated_completion(&message);
                    let active_id = thread["activeProviderThreadId"].clone();
                    let active = match active {
                        Some(pt) if !wake => {
                            Some(crate::fresh::conversation_thread(&tx, &tid, pt)?)
                        }
                        other => other,
                    };
                    let leaves_side_conversation =
                        !fresh && active.as_ref().is_some_and(|pt| pt["id"] != active_id);
                    let provider_thread = match active {
                        _ if fresh => None,
                        Some(pt) => Some(pt),
                        None => {
                            // A thread older than the last `/clear` holds cleared history.
                            let boundary = crate::fresh::boundary(
                                &tx.entities(&tid, "runs")?,
                                &tx.entities_where(&tid, "turnItems", "type", "user_message")?,
                            );
                            tx.entities_where(
                                &tid,
                                "providerThreads",
                                "providerInstanceId",
                                instance,
                            )?
                            .into_iter()
                            .filter(|pt| {
                                pt["ownerNodeId"].is_null()
                                    && pt["appThreadId"].as_str().is_none_or(|a| a == tid)
                                    && !crate::fresh::predates(pt, boundary)
                            })
                            .max_by_key(|pt| {
                                (
                                    pt["lastRunOrdinal"].as_u64().unwrap_or(0),
                                    pt["updatedAt"].as_str().unwrap_or_default().to_owned(),
                                )
                            })
                        }
                    };
                    let all_handoffs = tx.entities(&tid, "contextHandoffs")?;
                    let uncertain_for = |handoff: &Value, pt: &Value| {
                        handoff["toProviderThreadId"] == pt["id"]
                            && handoff["delivery"]["status"] == "pending"
                            && pt["nativeThreadRef"]["nativeId"].is_string()
                            && handoff["delivery"]["nativeThreadId"] == pt["nativeThreadRef"]["nativeId"]
                    };
                    let recover_history =
                        if let Some(pt) = provider_thread.as_ref().filter(|_| !fresh) {
                            let replace = pt["nativeMetadata"]["connRestoreKeptHistory"] == true
                                || all_handoffs.iter().any(|h| uncertain_for(h, pt));
                            if replace && crate::shell::has_native_background_work(&tx, &tid, pt)? {
                                return Err(
                                    "Stop the active background work before recovering the conversation.".into()
                                );
                            }
                            replace
                                || native_history::abandoned_native_session(&tx, &tid, pt)?
                                || native_history::rejected(&tx, &tid, &run, pt)?
                        } else {
                            false
                        };
                    let fork = match provider_thread {
                        Some(_) => None,
                        None if fresh => None,
                        None => crate::fork::native_fork_input(&tx, &tid)?,
                    };
                    let mut handoffs = all_handoffs.clone();
                    let mut ready = if all_handoffs.is_empty() {
                        Vec::new()
                    } else {
                        crate::merge_back::pending_for_run(
                            &all_handoffs,
                            &tx.entities(&tid, "runs")?,
                            &tx.entities(&tid, "messages")?,
                            &run,
                        )
                    };
                    if recover_history && let Some(pt) = provider_thread.as_ref() {
                        for pending in all_handoffs.iter().filter(|h| uncertain_for(h, pt)) {
                            if !ready.iter().any(|h| h["id"] == pending["id"]) {
                                ready.push(pending.clone());
                            }
                        }
                    }
                    let side_note = if !all_handoffs.is_empty()
                        && thread["lineage"]["sideChat"] == true
                        && !fresh
                        && !crate::merge_back::defers_inline(&message)
                    {
                        let runs = tx.entities(&tid, "runs")?;
                        let boundary = crate::fresh::boundary(
                            &runs,
                            &tx.entities_where(&tid, "turnItems", "type", "user_message")?,
                        );
                        all_handoffs
                            .iter()
                            .find(|h| {
                                h["strategy"] == "manual_context"
                                    && h["transferId"].is_string()
                                    && h["delivery"].is_null()
                                    && runs.iter().any(|r| {
                                        r["id"] == h["targetRunId"]
                                            && r["ordinal"].as_u64().is_some_and(|n| {
                                                n >= boundary
                                                    && n <= run["ordinal"].as_u64().unwrap_or(0)
                                            })
                                    })
                            })
                            .cloned()
                    } else {
                        None
                    };
                    handoffs.retain(|h| h.get("delivery").is_some_and(|d| !d.is_null()));
                    Ok(Some(TurnContext {
                        thread,
                        run,
                        message,
                        cwd,
                        worktree,
                        folder,
                        provider_thread,
                        fork,
                        handoffs,
                        ready,
                        side_note,
                        recover_history,
                        fresh,
                        leaves_side_conversation,
                    }))
                })();
                tx.rollback();
                context
            })
            .await?;
        let Some(mut context) = context else {
            return Err(StartError::Abandoned);
        };
        if let Some(cwd) = self.policy_override.as_ref().and_then(|p| p.cwd.clone()) {
            match &context.folder {
                // An override never moves a bound thread out of its folder.
                Some(folder) if *folder != cwd => {
                    return Err(StartError::Failed(format!(
                        "This thread is bound to the folder {folder}; the server's policy \
                         override names another folder ({cwd}). Conn will not start it there."
                    )));
                }
                Some(_) => {}
                None => {
                    context.cwd = Some(cwd);
                    context.worktree = None;
                }
            }
        }
        if context.run["status"] != "starting" {
            return Err(StartError::Abandoned);
        }
        let origin = &context.message["providerContinuation"];
        if origin.is_object()
            && (context.recover_history
                || context.run["providerInstanceId"] != origin["providerInstanceId"]
                || context
                    .provider_thread
                    .as_ref()
                    .is_none_or(|pt| pt["id"] != origin["providerThreadId"]))
        {
            self.end_run(thread_id, run_id, "cancelled", None, None, RunEnd::Settled)
                .await;
            return Err(StartError::Abandoned);
        }
        let voice = crate::commands::is_voice_request(&context.message);
        if voice {
            // The turn works in the call's session already, on the native thread loaded there.
            // Another session, another load or text would end it or miss it. What waits for the
            // thread's next text stays for that.
            let here = self
                .live_thread(thread_id)
                .is_some_and(|live| context.run["providerInstanceId"] == live.instance.as_str());
            if !here {
                return Err(StartError::Failed(
                    "The session of the spoken request ended before its run started.".into(),
                ));
            }
            context.recover_history = false;
            context.leaves_side_conversation = false;
            context.fork = None;
            context.side_note = None;
            context.ready.clear();
        }
        self.session_loaded(thread_id).await;
        // Upstream starts a turn under the checkout's lease, which worktree cleanup removes it under:
        // a start waits out a removal, and cleanup's last read sees a started run.
        let lease = match (&self.checkpoints, &context.cwd) {
            (Some(locks), Some(cwd)) => Some(locks.workspace(cwd).await),
            _ => None,
        };
        if let Some(worktree) = context.worktree.take() {
            self.ensure_worktree(worktree).await?;
        }
        let mut folder_identity = None;
        if let Some(folder) = &context.folder {
            crate::directory::verify_folder_async(folder.clone()).await?;
            folder_identity = crate::directory::folder_identity_async(folder.clone()).await;
        }
        // For a brand-new thread (no historical native conversation to auto-resume), capture
        // the missing baseline in parallel with read-only session open while holding `lease`,
        // joining strictly before `start_turn` so no tool write can contaminate the baseline.
        // Declared after `lease` and wrapped in `EarlyBaselineGuard` so any early `?` return
        // aborts the task before `lease` drops.
        // A bound folder takes no baseline: a capture would enroll the Git checkout around it.
        let mut early_baseline = if self.checkpoints.is_some()
            && context.provider_thread.is_none()
            && context.thread["lineage"]["sideChat"] != true
            && context.folder.is_none()
            && let Some(cwd) = context.cwd.clone()
        {
            let scope_id = crate::checkpoint::scope_id(thread_id);
            let run_ordinal = context.run["ordinal"].as_u64().unwrap_or(1);
            let inner = Arc::clone(self);
            let expected_scope = scope_id.clone();
            let expected_cwd = cwd.clone();
            Some(EarlyBaselineGuard {
                scope_id: expected_scope,
                cwd: expected_cwd,
                handle: Some(tokio::spawn(async move {
                    inner.capture_baseline(&scope_id, &cwd, run_ordinal).await;
                })),
            })
        } else {
            None
        };

        let model_selection: conn_contract::ModelSelection =
            from_json(context.run["modelSelection"].clone()).map_err(|e| e.to_string())?;
        let mut runtime_policy: RuntimePolicy = from_json(json!({
            "runtimeMode": context.thread["runtimeMode"],
            "interactionMode": context.thread["interactionMode"],
            "cwd": context.cwd,
        }))
        .map_err(|e| e.to_string())?;
        if let Some(policy) = &self.policy_override {
            policy.apply(&mut runtime_policy);
        }

        runtime_policy.bind_task_review(thread_id);
        let instance = context.run["providerInstanceId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let mut replaced_native = context
            .provider_thread
            .as_ref()
            .filter(|_| context.recover_history)
            .and_then(native_thread_id);
        let mut recovery_turn_item: Option<Value> = None;
        if context.recover_history {
            let old_pt = context.provider_thread.clone();
            if self
                .live_thread(thread_id)
                .is_some_and(|live| live.has_background_work())
                || old_pt.as_ref().is_some_and(|pt| {
                    pt["pendingBackgroundTasks"]
                        .as_array()
                        .is_some_and(|tasks| !tasks.is_empty())
                })
            {
                return Err(StartError::Failed(
                    "Stop the active background work before recovering the conversation.".into(),
                ));
            }
            // Upstream #51292: if portable rollback already opened a fresh native session on the live
            // connection, keep that live session open so agent-started dev servers survive the
            // resumed turn while still injecting the kept-history handoff.
            let reuse_rolled_back_live = old_pt.as_ref().is_some_and(|pt| {
                pt["nativeMetadata"]["connRestoreKeptHistory"] == true
                    && pt["nativeThreadRef"]["nativeId"]
                        .as_str()
                        .is_some_and(|fresh_id| {
                            !fresh_id.is_empty()
                                && self.live_thread(thread_id).is_some_and(|live| {
                                    lock(&live.state)
                                        .provider_thread
                                        .as_ref()
                                        .and_then(|live_pt| live_pt.native_thread_ref.as_ref())
                                        .is_some_and(|r| r.native_id.as_deref() == Some(fresh_id))
                                })
                        })
            });
            if reuse_rolled_back_live {
                if let Some(live) = self.live_thread(thread_id) {
                    lock(&live.state).provider_thread = None;
                    *lock(&live.loaded_key) = None;
                }
            } else {
                self.close_session(thread_id).await;
            }
            let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
            let old_pt_for_item = old_pt.clone();
            let (handoff, turn_item) = self
                .write(move |tx| {
                    let thread = tx.thread(&tid)?.ok_or("Missing recovery thread")?;
                    let run = tx
                        .entity(&tid, "runs", &rid)?
                        .filter(crate::commands::is_active)
                        .ok_or("Recovery run ended")?;
                    let handoff =
                        crate::provider_handoff::prepare_recovered_history(tx, &thread, &run)?;
                    tx.append(
                        Draft::new(&tid, "context-handoff.updated", handoff.clone())
                            .run(Some(&rid)),
                    )?;
                    let now = tx.now().to_owned();
                    let item = old_pt_for_item
                        .as_ref()
                        .map(|pt| recovery_handoff_turn_item(tx, &tid, &run, pt, &handoff, &now))
                        .transpose()?;
                    Ok((handoff, item))
                })
                .await?;
            recovery_turn_item = turn_item;
            insert_recovery_handoff(
                &mut context.ready,
                run_id,
                handoff,
                old_pt.as_ref().and_then(|pt| pt["id"].as_str()),
            );
            context.provider_thread = None;
        }
        // If a foreground-thread warm open is already in flight for this thread, wait for it so
        // we adopt the warm session instead of spawning a second CLI process.
        self.wait_for_prewarm(thread_id).await;
        // A live session of another instance closes; the run opens one on its own instance.
        // A fresh run releases the session too: each holds one native conversation
        // (`sessionsReleasedByFreshContext`). One still running background work stays open
        // beside the new session, as closing it would end that work.
        if let Some(live) = self.live_thread(thread_id).filter(|_| !voice) {
            let changed_policy = live
                .grok_launch_mode
                .as_ref()
                .is_some_and(|mode| mode != &runtime_policy.runtime_mode);
            if changed_policy && !context.fresh && live.has_background_work() {
                return Err(
                    "Stop the active Grok background work before switching its permission mode."
                        .to_owned()
                        .into(),
                );
            }
            // Adopted or promoted since the session opened: the next turn gets the
            // credential of its new role.
            let role_changed = live.subagent != is_subagent(&context.thread);
            // A busy session left behind by a user's fresh run would wake on its background work
            // and take turns outside the new conversation, so it ends; its release reports that
            // work (upstream #51118).
            let ends_busy_session = context.fresh && context.message["scheduledTaskId"].is_null();
            if !ends_busy_session && (context.fresh || role_changed) && live.has_background_work() {
                lock(&self.live).remove(thread_id);
                lock(&self.detached).push((thread_id.to_owned(), live));
            } else if role_changed
                || changed_policy
                || live.instance != instance
                || context.fresh
                || context.leaves_side_conversation
                || (context.folder.is_some()
                    && live
                        .folder_identity
                        .is_none_or(|seen| Some(seen) != folder_identity))
            {
                // A bound folder replaced at its path is another directory: the warm process
                // still works in the old one, so it ends and a new session opens at the path.
                // A session with no identity recorded at open is treated the same way.
                self.close_session(thread_id).await;
            }
        }
        let origin = &context.message["providerContinuation"];
        let replay_only = context.run["replayOnly"] == true;
        let matching_live = self.live_thread(thread_id).is_some_and(|live| {
            origin["generation"].is_string()
                && origin["providerInstanceId"] == live.instance
                && origin["providerSessionId"] == live.provider_session_id
        });
        if origin["generation"].is_string() && !matching_live {
            if !continuation_has_evidence(&context.message) {
                self.end_run(thread_id, run_id, "cancelled", None, None, RunEnd::Settled)
                    .await;
                return Err(StartError::Abandoned);
            }
            if replay_only {
                self.hold_replay_only(thread_id, run_id).await?;
                return Err(StartError::Abandoned);
            }
        }
        let mut live = match self.live_thread(thread_id) {
            Some(live) => live,
            // The run stays `starting`; the next server start picks it up (`restart.rs`).
            None if self.shutting_down() => return Err(StartError::ShuttingDown),
            None => {
                match self
                    .open_live(
                        thread_id,
                        &instance,
                        &format!("provider-session:{thread_id}:{run_id}"),
                        &model_selection,
                        &runtime_policy,
                    )
                    .await?
                {
                    Some(live) => live,
                    None if self.shutting_down() => return Err(StartError::ShuttingDown),
                    None => return Err(StartError::Abandoned),
                }
            }
        };

        // A warm session must still sit in the bound folder itself.
        if let Some(folder) = &context.folder
            && live.cwd.as_deref() != Some(folder.as_str())
        {
            return Err(StartError::Failed(format!(
                "This thread's provider session runs in {}, not in its folder {folder}. \
                 Conn will not continue the turn there.",
                live.cwd.as_deref().unwrap_or("an unknown folder")
            )));
        }
        live.touch(self.clock.now_millis());
        let known = lock(&live.state).provider_thread.clone();
        let stored = match (known, context.provider_thread.take()) {
            (Some(known), _) => Some(known),
            (None, Some(stored)) => Some(from_json(stored).map_err(|e| e.to_string())?),
            (None, None) => None,
        };
        // Upstream's `ProviderTurnStartService` resumes a thread with a native id at every turn
        // start; its session manager skips the load when the session already loaded that
        // native thread with this selection and policy. A rollback's own resume does not
        // count, so a send after a rollback on a new process resumes again.
        let mut reopened = false;
        let provider_thread = match stored {
            Some(stored) if stored.native_thread_ref.is_some() => {
                let key = thread_load_key(
                    live.session.as_ref(),
                    &stored,
                    &model_selection,
                    &runtime_policy,
                );
                let restart_source_run_id = context.run["restartContinuationOfRunId"]
                    .as_str()
                    .map(str::to_owned);
                if let Some(source_run_id) = &restart_source_run_id {
                    live.session
                        .retry_restart_load(RetryRestartLoadInput {
                            provider_thread: stored.clone(),
                            run_id: source_run_id.as_str().into(),
                            retry_run_id: run_id.into(),
                        })
                        .await;
                }
                if voice || lock(&live.loaded_key).as_deref() == Some(key.as_str()) {
                    stored
                } else {
                    let resume_input = ResumeThreadInput {
                        provider_thread: stored.clone(),
                        thread_id: Some(thread_id.into()),
                        model_selection: Some(model_selection.clone()),
                        runtime_policy: Some(runtime_policy.clone()),
                    };
                    let resumed = if restart_source_run_id.is_some() {
                        live.session
                            .resume_restart_thread(resume_input, run_id.into())
                            .await
                    } else if replay_only {
                        match live.session.resume_thread(resume_input).await {
                            Ok(resumed) => Ok(resumed),
                            Err(_) => {
                                self.hold_replay_only(thread_id, run_id).await?;
                                return Err(StartError::Abandoned);
                            }
                        }
                    } else {
                        // This RPC loads the conversation only. No turn has been submitted.
                        match live.session.resume_thread(resume_input.clone()).await {
                            Err(conn_provider::ProviderError::SessionStopped) => {
                                live = self
                                    .reopen_before_prompt(
                                        thread_id,
                                        run_id,
                                        &live,
                                        &model_selection,
                                        &runtime_policy,
                                    )
                                    .await?;
                                reopened = true;
                                live.session.resume_thread(resume_input).await
                            }
                            result => result,
                        }
                    };
                    match resumed {
                        Ok(resumed) => {
                            *lock(&live.loaded_key) = Some(thread_load_key(
                                live.session.as_ref(),
                                &resumed,
                                &model_selection,
                                &runtime_policy,
                            ));
                            resumed
                        }
                        Err(err)
                            if !context.recover_history
                                && !self.shutting_down()
                                && !context.message["providerContinuation"].is_object()
                                && native_history::native_session_load_failed(&err) =>
                        {
                            let old_json = to_json(&stored);
                            if self
                                .has_pending_background_work(thread_id, &live, &old_json)
                                .await?
                            {
                                return Err(StartError::Failed(
                                    "Stop the active background work before recovering the conversation."
                                        .into(),
                                ));
                            }
                            if !self
                                .mark_provider_thread_abandoned(
                                    thread_id, run_id, &old_json, "starting",
                                )
                                .await?
                            {
                                return Err(StartError::Abandoned);
                            }
                            self.close_session(thread_id).await;
                            let fresh_live = match self
                                .open_live(
                                    thread_id,
                                    &instance,
                                    &format!("provider-session:{thread_id}:{run_id}:recover"),
                                    &model_selection,
                                    &runtime_policy,
                                )
                                .await?
                            {
                                Some(fresh) => fresh,
                                None if self.shutting_down() => {
                                    return Err(StartError::ShuttingDown);
                                }
                                None => return Err(StartError::Abandoned),
                            };
                            let replacement = fresh_live
                                .session
                                .ensure_thread(EnsureThreadInput {
                                    thread_id: thread_id.into(),
                                    title: context.thread["title"].as_str().map(str::to_owned),
                                    model_selection: model_selection.clone(),
                                    runtime_policy: runtime_policy.clone(),
                                    existing_provider_thread: None,
                                })
                                .await
                                .map_err(|e| self.provider_start_error(e))?;
                            let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
                            let old_for_item = old_json.clone();
                            let (handoff, turn_item) = self
                                .write(move |tx| {
                                    let thread =
                                        tx.thread(&tid)?.ok_or("Missing recovery thread")?;
                                    let run = tx
                                        .entity(&tid, "runs", &rid)?
                                        .filter(|r| r["status"] == "starting")
                                        .ok_or("Recovery run ended")?;
                                    let handoff =
                                        crate::provider_handoff::prepare_recovered_history(
                                            tx, &thread, &run,
                                        )?;
                                    tx.append(
                                        Draft::new(
                                            &tid,
                                            "context-handoff.updated",
                                            handoff.clone(),
                                        )
                                        .run(Some(&rid)),
                                    )?;
                                    let now = tx.now().to_owned();
                                    let item = recovery_handoff_turn_item(
                                        tx,
                                        &tid,
                                        &run,
                                        &old_for_item,
                                        &handoff,
                                        &now,
                                    )?;
                                    Ok((handoff, item))
                                })
                                .await?;
                            recovery_turn_item = Some(turn_item);
                            insert_recovery_handoff(
                                &mut context.ready,
                                run_id,
                                handoff,
                                old_json["id"].as_str(),
                            );
                            context.recover_history = true;
                            replaced_native = native_thread_id(&old_json);
                            live = fresh_live;
                            *lock(&live.loaded_key) = Some(thread_load_key(
                                live.session.as_ref(),
                                &replacement,
                                &model_selection,
                                &runtime_policy,
                            ));
                            replacement
                        }
                        Err(err) => return Err(self.provider_start_error(err)),
                    }
                }
            }
            stored => {
                let thread = match stored {
                    Some(existing) => live
                        .session
                        .ensure_thread(EnsureThreadInput {
                            thread_id: thread_id.into(),
                            title: context.thread["title"].as_str().map(str::to_owned),
                            model_selection: model_selection.clone(),
                            runtime_policy: runtime_policy.clone(),
                            existing_provider_thread: Some(existing),
                        })
                        .await
                        .map_err(|e| self.provider_start_error(e))?,
                    // A fork's first turn: the provider forks the source's native thread.
                    None if context.fork.is_some() => {
                        let fork = context.fork.as_mut().map(|f| {
                            f.input.model_selection = Some(model_selection.clone());
                            f.input.runtime_policy = Some(runtime_policy.clone());
                            f.input.clone()
                        });
                        match fork {
                            Some(input) => match live.session.fork_thread(input).await {
                                Ok(thread) => thread,
                                Err(_) if self.shutting_down() => {
                                    return Err(StartError::ShuttingDown);
                                }
                                Err(_) => {
                                    let pending =
                                        context.fork.take().ok_or(StartError::Abandoned)?.transfer;
                                    let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
                                    let handoff = self
                                        .write(move |tx| {
                                            let thread = tx
                                                .thread(&tid)?
                                                .ok_or("Fork target disappeared")?;
                                            let run = tx
                                                .entity(&tid, "runs", &rid)?
                                                .filter(crate::commands::is_active)
                                                .ok_or("Fork run ended")?;
                                            let now = tx.now().to_owned();
                                            let place = crate::provider_handoff::Place {
                                                thread_id: &tid,
                                                run_id: &rid,
                                                root_node_id: run["rootNodeId"]
                                                    .as_str()
                                                    .unwrap_or_default(),
                                                ordinal: run["ordinal"].as_u64().unwrap_or(1),
                                                model_selection: &run["modelSelection"],
                                                created_by: &run["createdBy"],
                                                requires_full: true,
                                                queued: false,
                                                now: &now,
                                            };
                                            let switch = crate::provider_handoff::prepare_fork(
                                                tx, &thread, &place, &pending,
                                            )?;
                                            switch.append_records(tx, &tid, &rid, None)?;
                                            tx.append(
                                                Draft::new(
                                                    &tid,
                                                    "turn-item.updated",
                                                    switch.turn_item,
                                                )
                                                .run(Some(&rid)),
                                            )?;
                                            Ok(switch.handoff)
                                        })
                                        .await?;
                                    context.ready.push(handoff);
                                    live.session
                                        .ensure_thread(EnsureThreadInput {
                                            thread_id: thread_id.into(),
                                            title: context.thread["title"]
                                                .as_str()
                                                .map(str::to_owned),
                                            model_selection: model_selection.clone(),
                                            runtime_policy: runtime_policy.clone(),
                                            existing_provider_thread: None,
                                        })
                                        .await
                                        .map_err(|e| self.provider_start_error(e))?
                                }
                            },
                            None => return Err(StartError::Abandoned),
                        }
                    }
                    None => live
                        .session
                        .ensure_thread(EnsureThreadInput {
                            thread_id: thread_id.into(),
                            title: context.thread["title"].as_str().map(str::to_owned),
                            model_selection: model_selection.clone(),
                            runtime_policy: runtime_policy.clone(),
                            existing_provider_thread: None,
                        })
                        .await
                        .map_err(|e| self.provider_start_error(e))?,
                };
                *lock(&live.loaded_key) = Some(thread_load_key(
                    live.session.as_ref(),
                    &thread,
                    &model_selection,
                    &runtime_policy,
                ));
                thread
            }
        };
        let root = context.run["rootNodeId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let attempt_id = format!("{run_id}:attempt:1");
        let mut provider_thread_json = to_json(&provider_thread);
        if replaced_native.is_some() && native_thread_id(&provider_thread_json) == replaced_native {
            self.close_session(thread_id).await;
            return Err(StartError::Failed(
                "The provider returned the previous native thread during context recovery.".into(),
            ));
        }
        if provider_thread_json.is_object() {
            provider_thread_json["providerInstanceId"] = json!(instance);
            // `runningProviderThread` in upstream's `ProviderTurnStartService`.
            let ordinal = context.run["ordinal"].clone();
            if provider_thread_json["firstRunOrdinal"].is_null() {
                provider_thread_json["firstRunOrdinal"] = ordinal.clone();
            }
            provider_thread_json["lastRunOrdinal"] = ordinal;
            // Upstream marks it `active` here; the run's end marks it `idle` again
            // (`RunExecutionService`, `finalProviderThreadStatus`). `updatedAt` is the
            // write's time.
            provider_thread_json["status"] = json!("active");
        }
        if provider_thread_json
            .get("appThreadId")
            .is_none_or(Value::is_null)
        {
            provider_thread_json["appThreadId"] = json!(thread_id);
        }
        // The provider gets the running row and echoes it, as upstream's `startTurn` input.
        let provider_thread: ProviderThread =
            from_json(provider_thread_json.clone()).unwrap_or(provider_thread);
        {
            let mut state = lock(&live.state);
            state.provider_thread = Some(provider_thread.clone());
            state.streaming_mode = self
                .host
                .as_ref()
                .map_or_else(crate::ResponseStreamingMode::default, |host| {
                    host.response_streaming_mode(context.thread["projectId"].as_str())
                });
            state.active = Some(ActiveRun {
                run_id: run_id.to_owned(),
                ordinal: context.run["ordinal"].as_u64().unwrap_or(1),
                root_node_id: root.clone(),
                provider_turn_id: None,
                unsized_model: None,
            });
        }
        let (tid, rid, aid, root_id) = (
            thread_id.to_owned(),
            run_id.to_owned(),
            attempt_id.clone(),
            root.clone(),
        );
        // Save the destination along with the replacement provider thread. A crash between
        // this transaction and delivery must leave the fork/merge source eligible for replay.
        let mut rebound = Vec::new();
        if context.recover_history {
            for handoff in &mut context.ready {
                if crate::merge_back::is_provisional(&handoff["toProviderThreadId"]) {
                    handoff["toProviderThreadId"] = provider_thread_json["id"].clone();
                    rebound.push(handoff.clone());
                }
            }
        }
        let fork_transfer = context.fork.as_ref().map(|f| f.transfer.clone());
        let selected = (
            instance.clone(),
            model_selection
                .model
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
        let session_model = crate::commands::names_no_model(&to_json(&model_selection));
        let offered_window = self
            .providers
            .get(&selected.0)
            .and_then(|provider| provider.context_window(&selected.1));
        // The running row, for the handoff delivery after the write below takes its copy.
        let running_json = provider_thread_json.clone();
        // A bound folder gets a scope, so its conversation can be rewound, but no capture: its
        // checkpoints stay `missing`, as a capture would enroll the Git checkout around it.
        let checkpoint_cwd = self
            .checkpoints
            .as_ref()
            .and(context.cwd.clone())
            .filter(|_| context.thread["lineage"]["sideChat"] != true);
        let started = self
            .write(move |tx| {
                let Some(mut run) = tx.entity(&tid, "runs", &rid)? else {
                    return Ok(None);
                };
                if run["status"] != "starting" {
                    return Ok(None);
                }
                let now = tx.now().to_owned();
                let pt_id = provider_thread_json["id"].clone();
                let activating = tx
                    .thread(&tid)?
                    .is_some_and(|thread| thread["activeProviderThreadId"] != pt_id);
                let draft = |event_type, payload| {
                    Draft::new(&tid, event_type, payload)
                        .run(Some(&rid))
                        .node(Some(&root_id))
                };
                for mut handoff in rebound {
                    handoff["updatedAt"] = json!(now);
                    tx.append(draft("context-handoff.updated", handoff))?;
                }
                if let Some(mut item) = recovery_turn_item {
                    item["providerThreadId"] = pt_id.clone();
                    item["toProviderThreadId"] = pt_id.clone();
                    tx.append(draft("turn-item.updated", item))?;
                }
                let mut stored_row = None;
                let mut native_has_turns = false;
                // `providerTurnOrdinal`: after every turn already on the provider thread, as a
                // goal run Codex continued holds more turns than runs.
                let turn_ordinal = match provider_thread_json["id"].as_str() {
                    Some(id) => tx
                        .entities_where(&tid, "providerTurns", "providerThreadId", id)?
                        .iter()
                        .filter_map(|turn| turn["ordinal"].as_u64())
                        .max()
                        .unwrap_or(0),
                    None => 0,
                } + 1;
                if let Some(id) = provider_thread_json["id"].as_str() {
                    let mut running = provider_thread_json.clone();
                    running["updatedAt"] = json!(now);
                    let stored = tx.entity(&tid, "providerThreads", id)?;
                    if let Some(stored) = &stored {
                        native_has_turns = native_history::native_thread_has_turns(
                            tx,
                            &tid,
                            stored,
                            &provider_thread_json,
                        )?;
                    }
                    // The session's cached row predates goal updates the provider reported since.
                    if let Some(goal) = stored.and_then(|stored| stored.get("goal").cloned()) {
                        running["goal"] = goal;
                    }
                    tx.append(
                        Draft::new(&tid, "provider-thread.updated", running.clone())
                            .instance_of(&run),
                    )?;
                    stored_row = Some(running);
                }
                if let Some(transfer) = &fork_transfer {
                    tx.append(
                        Draft::new(
                            &tid,
                            "context-transfer.updated",
                            crate::fork::consumed(transfer, &provider_thread_json, &run, &now),
                        )
                        .instance_of(&run)
                        .run(Some(&rid)),
                    )?;
                }
                // The provider row also activates the pointer in the projection.
                // Preserve the normal turn-start metadata event for a newly selected thread.
                if activating && let Some(mut thread) = tx.thread(&tid)? {
                    thread["activeProviderThreadId"] = pt_id.clone();
                    tx.append(
                        Draft::new(&tid, "thread.metadata-updated", thread).payload_instance(),
                    )?;
                }
                let mut attempt = json!({
                    "id": aid,
                    "runId": rid,
                    "attemptOrdinal": 1,
                    "rootNodeId": root_id,
                    "providerInstanceId": run["providerInstanceId"],
                    "providerThreadId": pt_id,
                    "providerTurnId": null,
                    "reason": "initial",
                    "status": "running",
                    "startedAt": now,
                    "completedAt": null,
                });
                if provider_thread_json["driver"] == "codex"
                    && let Some(native) = native_thread_id(&provider_thread_json)
                {
                    attempt["nativeThreadId"] = json!(native);
                }
                tx.append(draft("run-attempt.created", attempt))?;
                run["status"] = json!("running");
                run["startedAt"] = json!(now);
                run["activeAttemptId"] = json!(aid);
                run["providerThreadId"] = pt_id.clone();
                tx.append(draft("run.updated", run.clone()))?;
                let mut scope = None;
                if let Some(mut node) = tx.entity(&tid, "nodes", &root_id)? {
                    if let Some(cwd) = &checkpoint_cwd {
                        scope = Some(crate::checkpoint::ensure_scope(
                            tx, &tid, &run, &mut node, &pt_id, cwd,
                        )?);
                    }
                    node["status"] = json!("running");
                    node["startedAt"] = json!(now);
                    node["providerThreadId"] = pt_id;
                    tx.append(draft("node.updated", node))?;
                }
                let (instance, model) = &selected;
                // The session's own model is not known by name, so no size is kept for it.
                let window = if session_model {
                    None
                } else {
                    tx.keep_context_window(&tid, instance, model, offered_window)?
                };
                Ok(Some((
                    scope,
                    stored_row,
                    turn_ordinal,
                    native_has_turns,
                    window,
                )))
            })
            .await?;
        let Some((scope, stored_row, turn_ordinal, native_has_turns, context_window)) = started
        else {
            live.take_active();
            return Err(StartError::Abandoned);
        };
        if let Some(active) = lock(&live.state).active.as_mut() {
            active.unsized_model = unsized_model(&context.run, context_window);
        }
        // The turn, the live cache and the handoffs get the row just stored, goal included: a
        // provider shows a goal change only against the row its turn started with.
        let (provider_thread, running_json) = match stored_row {
            Some(row) => {
                let provider_thread = from_json(row.clone()).unwrap_or(provider_thread);
                lock(&live.state).provider_thread = Some(provider_thread.clone());
                (provider_thread, row)
            }
            None => (provider_thread, running_json),
        };
        // The baseline holds no change of this turn: the provider has not had the message.
        if let Some((scope_id, cwd)) = scope.filter(|_| context.folder.is_none()) {
            let run_ordinal = context.run["ordinal"].as_u64().unwrap_or(1);
            match early_baseline.take() {
                Some(guard) if guard.scope_id == scope_id && guard.cwd == cwd => {
                    let _ = guard.into_handle().await;
                }
                Some(guard) => {
                    drop(guard);
                    self.capture_baseline(&scope_id, &cwd, run_ordinal).await;
                }
                None => {
                    self.capture_baseline(&scope_id, &cwd, run_ordinal).await;
                }
            }
        } else {
            drop(early_baseline.take());
        }
        drop(lease);
        if let Some(observer) = &self.observer {
            observer
                .turn_started(crate::TurnPoint {
                    thread_id: thread_id.to_owned(),
                    run_id: run_id.to_owned(),
                    run_ordinal: context.run["ordinal"].as_u64().unwrap_or(1),
                    root_node_id: root.clone(),
                    cwd: context.cwd.clone(),
                })
                .await;
        }

        if self.shutting_down() {
            return Err(StartError::ShuttingDown);
        }
        let app_thread = from_json(context.thread.clone()).map_err(|e| e.to_string())?;
        let (user_text, injected) = provider_text(&context.message);
        let delivery = self
            .deliver_handoffs(
                &live,
                &context.ready,
                &context.handoffs,
                &context.message,
                &provider_thread,
                &running_json,
                thread_id,
                run_id,
                &user_text,
            )
            .await?;
        let intro = delivery
            .as_ref()
            .map(|plan| plan.inline_text())
            .into_iter()
            .chain(
                context
                    .side_note
                    .as_ref()
                    .and_then(|note| note["summaryText"].as_str())
                    .map(str::to_owned),
            )
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = crate::handoff::with_inline_context(&intro, &user_text);
        let input = TurnInput {
            native_thread_has_turns: Some(native_has_turns),
            restart_continuation_of_run_id: context.run["restartContinuationOfRunId"]
                .as_str()
                .map(Into::into),
            app_context: self
                .app_context(thread_id.to_owned())
                .await
                .unwrap_or_default(),
            app_thread,
            thread_id: thread_id.into(),
            run_id: run_id.into(),
            run_ordinal: context.run["ordinal"].as_u64().unwrap_or(1) as u32,
            provider_turn_ordinal: u32::try_from(turn_ordinal).unwrap_or(u32::MAX),
            attempt_id: attempt_id.as_str().into(),
            root_node_id: root.as_str().into(),
            provider_thread,
            message: TurnMessage {
                created_by: from_json(context.message["createdBy"].clone())
                    .unwrap_or(conn_contract::OrchestrationV2Actor::User),
                creation_source: from_json(context.message["creationSource"].clone())
                    .unwrap_or(conn_contract::OrchestrationV2CreationSource::Web),
                scheduled_task_id: context.message["scheduledTaskId"]
                    .as_str()
                    .map(str::to_owned),
                sender_thread_id: context.message["senderThreadId"]
                    .as_str()
                    .map(str::to_owned),
                injected: conn_provider::InjectedText {
                    before: text.len().saturating_sub(user_text.len()),
                    ..injected
                },
                message_id: context.run["userMessageId"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                text,
                attachments: from_json(context.message["attachments"].clone()).unwrap_or_default(),
            },
            model_selection,
            context_window,
            runtime_policy,
        };
        // A Stop that ended the run meanwhile abandoned it; the provider never hears of it.
        let rid = run_id.to_owned();
        let abandoned = self
            .db(move |store| store.tx().map(|mut tx| tx.start_abandoned(&rid, false)))
            .await
            .unwrap_or(false);
        // Check the queue's owner first. The adapter checks and consumes the exact buffer
        // generation under its own lock, even if its process restarted inside this session.
        let mut active_delivery = delivery;
        let mut active_running_json = running_json;
        let started = if abandoned {
            Err(StartError::Abandoned)
        } else if self.shutting_down() {
            Err(StartError::ShuttingDown)
        } else {
            let mut input = input;
            let origin = &context.message["providerContinuation"];
            if origin.is_object()
                && (origin["providerInstanceId"] != live.instance
                    || origin["providerThreadId"] != input.provider_thread.id.as_str())
            {
                live.take_active();
                self.end_run(thread_id, run_id, "cancelled", None, None, RunEnd::Settled)
                    .await;
                return Err(StartError::Abandoned);
            }
            let replay = origin["generation"].as_str().filter(|_| {
                input.message.is_provider_continuation()
                    && origin["providerSessionId"] == live.provider_session_id
            });
            let replayed = match replay {
                Some(generation) => {
                    live.session
                        .replay_continuation(input.clone(), generation.to_owned())
                        .await
                }
                None => Ok(false),
            };
            let result = match replayed {
                Ok(false) if replay_only => {
                    live.take_active();
                    self.hold_replay_only(thread_id, run_id).await?;
                    return Err(StartError::Abandoned);
                }
                Ok(false) => {
                    if origin["generation"].is_string() {
                        // The process may have produced more output while this start waited.
                        self.stored(&live).await;
                        let tid = thread_id.to_owned();
                        let mid = input.message.message_id.as_str().to_owned();
                        let latest = self
                            .db(move |store| store.tx()?.entity(&tid, "messages", &mid))
                            .await?
                            .ok_or(StartError::Abandoned)?;
                        if !continuation_has_evidence(&latest) {
                            live.take_active();
                            self.end_run(
                                thread_id,
                                run_id,
                                "cancelled",
                                None,
                                None,
                                RunEnd::Settled,
                            )
                            .await;
                            return Err(StartError::Abandoned);
                        }
                        let (text, _) = provider_text(&latest);
                        input.message.text = crate::handoff::with_inline_context(&intro, &text);
                        self.check_unsent_start(thread_id, run_id, None).await?;
                        input.message.creation_source =
                            conn_contract::OrchestrationV2CreationSource::Server;
                    }
                    live.session.start_turn(input.clone()).await
                }
                other => other.map(|_| ()),
            };
            match result {
                Ok(()) => Ok(()),
                Err(conn_provider::ProviderError::TurnNotSent)
                    if !reopened
                        && !voice
                        && input.restart_continuation_of_run_id.is_none()
                        && input.provider_thread.native_thread_ref.is_some() =>
                {
                    self.resume_unsent_turn(&live, input).await
                }
                Err(err)
                    if !context.recover_history
                        && !self.shutting_down()
                        && !origin.is_object()
                        && native_history::native_session_load_failed(&err) =>
                {
                    // Restore pending handoff markers for the lost native session before recovering.
                    if let Some(plan) = active_delivery.take()
                        && let Err(error) = self
                            .persist_handoffs(thread_id, run_id, plan.handoffs)
                            .await
                    {
                        eprintln!(
                            "conn-engine: could not restore unsent context handoffs: {error}"
                        );
                    }
                    if self
                        .has_pending_background_work(thread_id, &live, &active_running_json)
                        .await
                        .unwrap_or(true)
                    {
                        Err(StartError::Failed(err.to_string()))
                    } else {
                        let lost_thread_json = active_running_json.clone();
                        self.recover_lost_native_session_on_start(
                            thread_id,
                            run_id,
                            &attempt_id,
                            &root,
                            &instance,
                            &mut context,
                            &lost_thread_json,
                            &user_text,
                            &input,
                            &mut active_delivery,
                            &mut active_running_json,
                        )
                        .await
                    }
                }
                Err(err) => Err(self.provider_start_error(err)),
            }
        };
        if started.is_ok()
            && let Some(native) = native_thread_id(&active_running_json)
            && let Some(mut note) = context.side_note
        {
            note["toProviderThreadId"] = active_running_json["id"].clone();
            note["delivery"] = json!({"nativeThreadId":native,"status":"inline","itemIds":[]});
            if let Err(error) = self.persist_handoffs(thread_id, run_id, vec![note]).await {
                eprintln!("conn-engine: could not record side chat context delivery: {error}");
            }
        }
        // Inline history went with the prompt, or the handoffs wait as they were.
        if let Some(plan) = active_delivery {
            let native = native_thread_id(&active_running_json);
            let records = if started.is_ok() {
                plan.recorded(native.as_deref(), "inline")
            } else {
                plan.handoffs.clone()
            };
            // After the provider took the prompt, a failed record must not stop the turn.
            if let Err(error) = self.persist_handoffs(thread_id, run_id, records).await {
                eprintln!("conn-engine: could not record a context handoff delivery: {error}");
            }
        }
        started
    }

    async fn hold_replay_only(&self, thread_id: &str, run_id: &str) -> Result<(), StartError> {
        let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
        self.write(move |tx| {
            if let Some(run) = tx.active_run(&tid)?.filter(|r| r["id"] == rid) {
                crate::commands::settle_provider_thread(
                    tx,
                    &tid,
                    &run,
                    "idle",
                    crate::commands::IdleWrite::WhileActive,
                )?;
                crate::restart::hold(tx, &tid, &run)?;
                tx.cancel_replay_start(&rid)?;
            }
            Ok(())
        })
        .await?;
        Ok(())
    }

    /// Replace the session, never the native conversation. Check Stop both before
    /// reopening and at the final send boundary, since loading the provider can block.
    async fn reopen_before_prompt(
        self: &Arc<Self>,
        thread_id: &str,
        run_id: &str,
        previous: &Arc<LiveThread>,
        selection: &conn_contract::ModelSelection,
        policy: &RuntimePolicy,
    ) -> Result<Arc<LiveThread>, StartError> {
        self.check_unsent_start(thread_id, run_id, None).await?;
        if self
            .live_thread(thread_id)
            .is_some_and(|live| Arc::ptr_eq(&live, previous))
        {
            self.close_session(thread_id).await;
        }
        self.check_unsent_start(thread_id, run_id, None).await?;
        let live = self
            .open_live(
                thread_id,
                &previous.instance,
                &format!("provider-session:{thread_id}:{run_id}:reopen"),
                selection,
                policy,
            )
            .await?;
        match live {
            Some(live)
                if live.folder_identity == previous.folder_identity && live.cwd == previous.cwd =>
            {
                Ok(live)
            }
            Some(_) => Err(StartError::Failed(
                "The provider session's folder changed before delivery.".into(),
            )),
            None if self.shutting_down() => Err(StartError::ShuttingDown),
            None => Err(StartError::Abandoned),
        }
    }

    async fn check_unsent_start(
        &self,
        thread_id: &str,
        run_id: &str,
        rebind: Option<(String, String)>,
    ) -> Result<(), StartError> {
        let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
        let current = self
            .write(move |tx| {
                if tx.start_abandoned(&rid, false) || tx.start_accepted(&rid) {
                    return Ok(false);
                }
                let Some(run) = tx.active_run(&tid)?.filter(|run| run["id"] == rid) else {
                    return Ok(false);
                };
                if let Some((provider_thread, session)) = rebind {
                    // Preserve roster and goal changes made while the old session closed.
                    let mut row = tx
                        .entity(&tid, "providerThreads", &provider_thread)?
                        .ok_or("Missing provider thread during resume")?;
                    row["providerSessionId"] = json!(session);
                    row["updatedAt"] = json!(tx.now());
                    tx.append(Draft::new(&tid, "provider-thread.updated", row).instance_of(&run))?;
                }
                Ok(true)
            })
            .await?;
        if self.shutting_down() {
            Err(StartError::ShuttingDown)
        } else if current {
            Ok(())
        } else {
            Err(StartError::Abandoned)
        }
    }

    /// The adapter proved the writer never took the request. Move the existing attempt
    /// off the dead session before its release pump can detach the run. A lost reply
    /// (SessionStopped) is never sufficient evidence to enter this path.
    async fn resume_unsent_turn(
        self: &Arc<Self>,
        previous: &Arc<LiveThread>,
        mut input: TurnInput,
    ) -> Result<(), StartError> {
        let tid = input.thread_id.as_str();
        let rid = input.run_id.as_str();
        let (active, streaming_mode) = {
            let mut state = lock(&previous.state);
            if state.active.as_ref().is_none_or(|a| a.run_id != rid) {
                return Err(StartError::Abandoned);
            }
            (state.active.take(), state.streaming_mode)
        };
        let live = self
            .reopen_before_prompt(
                tid,
                rid,
                previous,
                &input.model_selection,
                &input.runtime_policy,
            )
            .await?;
        let mut resumed = live
            .session
            .resume_thread(ResumeThreadInput {
                provider_thread: input.provider_thread.clone(),
                thread_id: Some(input.thread_id.clone()),
                model_selection: Some(input.model_selection.clone()),
                runtime_policy: Some(input.runtime_policy.clone()),
            })
            .await
            .map_err(|e| self.provider_start_error(e))?;
        if resumed.id != input.provider_thread.id
            || resumed.native_thread_ref != input.provider_thread.native_thread_ref
        {
            return Err(StartError::Failed(
                "The provider resumed a different conversation.".into(),
            ));
        }
        resumed.status = input.provider_thread.status;
        resumed.provider_session_id = Some(live.provider_session_id.clone());
        *lock(&live.loaded_key) = Some(thread_load_key(
            live.session.as_ref(),
            &resumed,
            &input.model_selection,
            &input.runtime_policy,
        ));
        {
            let mut state = lock(&live.state);
            state.provider_thread = Some(resumed.clone());
            state.streaming_mode = streaming_mode;
            state.active = active;
        }
        input.provider_thread = resumed;
        self.check_unsent_start(
            tid,
            rid,
            Some((
                input.provider_thread.id.as_str().to_owned(),
                live.provider_session_id.clone(),
            )),
        )
        .await?;
        live.session
            .start_turn(input)
            .await
            .map_err(|e| self.provider_start_error(e))
    }

    async fn has_pending_background_work(
        &self,
        thread_id: &str,
        live: &Arc<LiveThread>,
        provider_thread: &Value,
    ) -> Result<bool, StartError> {
        if live.has_background_work()
            || provider_thread["pendingBackgroundTasks"]
                .as_array()
                .is_some_and(|tasks| !tasks.is_empty())
        {
            return Ok(true);
        }
        let tid = thread_id.to_owned();
        let pt = provider_thread.clone();
        self.db(move |store| {
            let tx = store.tx()?;
            let pending = crate::shell::has_native_background_work(&tx, &tid, &pt);
            tx.rollback();
            pending
        })
        .await
        .map_err(StartError::Failed)
    }

    async fn mark_provider_thread_abandoned(
        &self,
        thread_id: &str,
        run_id: &str,
        provider_thread: &Value,
        expected_run_status: &str,
    ) -> Result<bool, StartError> {
        if provider_thread["status"] == "error" {
            return Ok(true);
        }
        let tid = thread_id.to_owned();
        let rid = run_id.to_owned();
        let mut pt = provider_thread.clone();
        let expected = expected_run_status.to_owned();
        self.write(move |tx| {
            let Some(run) = tx.entity(&tid, "runs", &rid)? else {
                return Ok(false);
            };
            if run["status"] != expected {
                return Ok(false);
            }
            let now = tx.now().to_owned();
            pt["status"] = json!("error");
            pt["updatedAt"] = json!(now);
            tx.append(Draft::new(&tid, "provider-thread.updated", pt).instance_of(&run))?;
            Ok(true)
        })
        .await
        .map_err(StartError::Failed)
    }

    /// The turn start (not resume) found the native session gone before any prompt was sent.
    /// Recover into a fresh native session with a context handoff within this running run.
    #[expect(
        clippy::too_many_arguments,
        reason = "turn-start recovery state passed from try_start_turn"
    )]
    async fn recover_lost_native_session_on_start(
        self: &Arc<Self>,
        thread_id: &str,
        run_id: &str,
        attempt_id: &str,
        root: &str,
        instance: &str,
        context: &mut TurnContext,
        lost_thread_json: &Value,
        user_text: &str,
        original_input: &TurnInput,
        active_delivery: &mut Option<crate::handoff::Delivery>,
        active_running_json: &mut Value,
    ) -> Result<(), StartError> {
        let old_native = native_thread_id(lost_thread_json);
        if !self
            .mark_provider_thread_abandoned(thread_id, run_id, lost_thread_json, "running")
            .await?
        {
            return Err(StartError::Abandoned);
        }
        // Detach the active run from the dead session before closing it so its release
        // pump does not fail the run we are recovering onto a fresh session.
        if let Some(old_live) = self.live_thread(thread_id) {
            old_live.take_active();
        }
        self.close_session(thread_id).await;
        let fresh_live = match self
            .open_live(
                thread_id,
                instance,
                &format!("provider-session:{thread_id}:{run_id}:recover"),
                &original_input.model_selection,
                &original_input.runtime_policy,
            )
            .await?
        {
            Some(live) => live,
            None if self.shutting_down() => return Err(StartError::ShuttingDown),
            None => return Err(StartError::Abandoned),
        };
        let replacement = fresh_live
            .session
            .ensure_thread(EnsureThreadInput {
                thread_id: thread_id.into(),
                title: context.thread["title"].as_str().map(str::to_owned),
                model_selection: original_input.model_selection.clone(),
                runtime_policy: original_input.runtime_policy.clone(),
                existing_provider_thread: None,
            })
            .await
            .map_err(|e| self.provider_start_error(e))?;
        let mut recovered_json = to_json(&replacement);
        let new_native = native_thread_id(&recovered_json);
        if new_native.is_none() || new_native == old_native {
            self.close_session(thread_id).await;
            return Err(StartError::Failed(
                "The provider returned the previous native thread during context recovery.".into(),
            ));
        }
        if recovered_json.is_object() {
            recovered_json["providerInstanceId"] = json!(instance);
            let ordinal = context.run["ordinal"].clone();
            if recovered_json["firstRunOrdinal"].is_null() {
                recovered_json["firstRunOrdinal"] = ordinal.clone();
            }
            recovered_json["lastRunOrdinal"] = ordinal;
            recovered_json["status"] = json!("active");
            recovered_json["contextUsage"] = Value::Null;
        }
        if recovered_json.get("appThreadId").is_none_or(Value::is_null) {
            recovered_json["appThreadId"] = json!(thread_id);
        }
        let (tid, rid, aid, root_id) = (
            thread_id.to_owned(),
            run_id.to_owned(),
            attempt_id.to_owned(),
            root.to_owned(),
        );
        let lost_for_item = lost_thread_json.clone();
        let recovered_for_write = recovered_json.clone();
        let committed = self
            .write(move |tx| {
                let Some(mut run) = tx.entity(&tid, "runs", &rid)? else {
                    return Ok(None);
                };
                if run["status"] != "running" {
                    return Ok(None);
                }
                let Some(thread) = tx.thread(&tid)? else {
                    return Ok(None);
                };
                let now = tx.now().to_owned();
                let mut handoff =
                    crate::provider_handoff::prepare_recovered_history(tx, &thread, &run)?;
                let pt_id = recovered_for_write["id"].clone();
                handoff["toProviderThreadId"] = pt_id.clone();
                let mut item =
                    recovery_handoff_turn_item(tx, &tid, &run, &lost_for_item, &handoff, &now)?;
                item["providerThreadId"] = pt_id.clone();
                item["toProviderThreadId"] = pt_id.clone();
                let draft = |event_type, payload| {
                    Draft::new(&tid, event_type, payload)
                        .run(Some(&rid))
                        .node(Some(&root_id))
                };
                tx.append(draft("context-handoff.updated", handoff.clone()))?;
                tx.append(draft("turn-item.updated", item))?;
                let mut running = recovered_for_write.clone();
                running["updatedAt"] = json!(now);
                tx.append(
                    Draft::new(&tid, "provider-thread.updated", running.clone()).instance_of(&run),
                )?;
                if thread["activeProviderThreadId"] != pt_id {
                    let mut updated_thread = thread;
                    updated_thread["activeProviderThreadId"] = pt_id.clone();
                    tx.append(
                        Draft::new(&tid, "thread.metadata-updated", updated_thread)
                            .payload_instance(),
                    )?;
                }
                if let Some(mut attempt) = tx.entity(&tid, "attempts", &aid)? {
                    attempt["providerThreadId"] = pt_id.clone();
                    if let Some(native) = native_thread_id(&running) {
                        attempt["nativeThreadId"] = json!(native);
                    }
                    tx.append(draft("run-attempt.updated", attempt))?;
                }
                run["providerThreadId"] = pt_id.clone();
                tx.append(draft("run.updated", run))?;
                if let Some(mut node) = tx.entity(&tid, "nodes", &root_id)? {
                    node["providerThreadId"] = pt_id.clone();
                    tx.append(draft("node.updated", node))?;
                }
                let turn_ordinal = match pt_id.as_str() {
                    Some(id) => tx
                        .entities_where(&tid, "providerTurns", "providerThreadId", id)?
                        .iter()
                        .filter_map(|turn| turn["ordinal"].as_u64())
                        .max()
                        .unwrap_or(0),
                    None => 0,
                } + 1;
                Ok(Some((handoff, running, turn_ordinal)))
            })
            .await?;
        let Some((handoff, stored_running, turn_ordinal)) = committed else {
            return Err(StartError::Abandoned);
        };
        let recovered_pt: ProviderThread = from_json(stored_running.clone()).unwrap_or(replacement);
        {
            let mut state = lock(&fresh_live.state);
            state.provider_thread = Some(recovered_pt.clone());
            state.streaming_mode = self
                .host
                .as_ref()
                .map_or_else(crate::ResponseStreamingMode::default, |host| {
                    host.response_streaming_mode(context.thread["projectId"].as_str())
                });
            state.active = Some(ActiveRun {
                run_id: run_id.to_owned(),
                ordinal: context.run["ordinal"].as_u64().unwrap_or(1),
                root_node_id: root.to_owned(),
                provider_turn_id: None,
                unsized_model: unsized_model(&context.run, original_input.context_window),
            });
        }
        *lock(&fresh_live.loaded_key) = Some(thread_load_key(
            fresh_live.session.as_ref(),
            &recovered_pt,
            &original_input.model_selection,
            &original_input.runtime_policy,
        ));
        insert_recovery_handoff(
            &mut context.ready,
            run_id,
            handoff,
            lost_thread_json["id"].as_str(),
        );
        for h in &mut context.ready {
            if crate::merge_back::is_provisional(&h["toProviderThreadId"]) {
                h["toProviderThreadId"] = stored_running["id"].clone();
            }
        }
        if self.shutting_down() {
            return Err(StartError::ShuttingDown);
        }
        *active_delivery = self
            .deliver_handoffs(
                &fresh_live,
                &context.ready,
                &context.handoffs,
                &context.message,
                &recovered_pt,
                &stored_running,
                thread_id,
                run_id,
                user_text,
            )
            .await?;
        let intro = active_delivery
            .as_ref()
            .map(|plan| plan.inline_text())
            .into_iter()
            .chain(
                context
                    .side_note
                    .as_ref()
                    .and_then(|note| note["summaryText"].as_str())
                    .map(str::to_owned),
            )
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = crate::handoff::with_inline_context(&intro, user_text);
        let mut recovered_input = original_input.clone();
        recovered_input.provider_thread = recovered_pt;
        recovered_input.provider_turn_ordinal = u32::try_from(turn_ordinal).unwrap_or(u32::MAX);
        recovered_input.message.injected.before = text.len().saturating_sub(user_text.len());
        recovered_input.message.text = text;
        // The replacement native thread has no accepted attempts (upstream `resumeFellBack`), so
        // the provider opens it fresh rather than resuming a session that was never written.
        recovered_input.native_thread_has_turns = Some(false);
        *active_running_json = stored_running;
        let rid = run_id.to_owned();
        let abandoned = self
            .db(move |store| store.tx().map(|mut tx| tx.start_abandoned(&rid, false)))
            .await
            .unwrap_or(false);
        if abandoned {
            return Err(StartError::Abandoned);
        }
        if self.shutting_down() {
            return Err(StartError::ShuttingDown);
        }
        fresh_live
            .session
            .start_turn(recovered_input)
            .await
            .map_err(|e| self.provider_start_error(e))
    }

    /// `deliverContextHandoffs` for this run's ready handoffs: injected into the native
    /// thread when the provider can, else returned to go inline ahead of the user's text.
    #[expect(
        clippy::too_many_arguments,
        reason = "the turn start's parts a delivery reads, without a struct of its own"
    )]
    async fn deliver_handoffs(
        &self,
        live: &Arc<LiveThread>,
        ready: &[Value],
        handoffs: &[Value],
        message: &Value,
        provider_thread: &ProviderThread,
        provider_thread_json: &Value,
        thread_id: &str,
        run_id: &str,
        user_text: &str,
    ) -> Result<Option<crate::handoff::Delivery>, StartError> {
        let defer_inline = crate::merge_back::defers_inline(message);
        let injects = live.session.injects_history();
        if ready.is_empty() || (defer_inline && !injects) {
            return Ok(None);
        }
        // A handoff made before its run had a provider thread now names the run's.
        let ready: Vec<Value> = ready
            .iter()
            .cloned()
            .map(|mut h| {
                if crate::merge_back::is_provisional(&h["toProviderThreadId"]) {
                    h["toProviderThreadId"] = provider_thread_json["id"].clone();
                }
                h
            })
            .collect();
        let native = native_thread_id(provider_thread_json);
        let delivered: Vec<String> = handoffs
            .iter()
            .filter(|h| {
                h["toProviderThreadId"] == provider_thread_json["id"]
                    && native.is_some()
                    && h["delivery"]["nativeThreadId"].as_str() == native.as_deref()
                    && h["delivery"]["status"] != "pending"
            })
            .flat_map(|h| {
                h["delivery"]["itemIds"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|id| id.as_str().map(str::to_owned))
            .collect();
        let budget = crate::handoff::budget(
            crate::handoff::token_cap(
                std::env::var("CONN_CONTEXT_HANDOFF_TOKEN_CAP")
                    .ok()
                    .as_deref(),
            ),
            user_text,
            &message["attachments"],
            &provider_thread_json["contextUsage"],
            0,
            None,
        );
        let plan = crate::handoff::plan_delivery(
            &ready,
            native.as_deref(),
            provider_thread_json["appThreadId"].as_str(),
            budget,
            &delivered,
            injects,
        )
        .map_err(|e| StartError::Failed(e.message().to_owned()))?;
        let Some(plan) = plan else {
            return Ok(None);
        };
        // Before the provider hears of it; a record that cannot be written stops the turn.
        self.persist_handoffs(
            thread_id,
            run_id,
            plan.recorded(native.as_deref(), "pending"),
        )
        .await
        .map_err(|e| StartError::Failed(format!("Could not record the context handoff: {e}")))?;
        if injects && native.is_some() {
            let injected = live
                .session
                .inject_history(conn_provider::InjectHistoryInput {
                    provider_thread: provider_thread.clone(),
                    items: crate::handoff::response_items(&plan.messages, &plan.context),
                })
                .await
                .map_err(|e| self.provider_start_error(e))?;
            if injected {
                self.persist_handoffs(
                    thread_id,
                    run_id,
                    plan.recorded(native.as_deref(), "injected"),
                )
                .await
                .map_err(|e| {
                    StartError::Failed(format!("Could not record the context handoff: {e}"))
                })?;
                return Ok(None);
            }
        }
        if defer_inline {
            // Native injection declined. Undo our pending marker so this ready
            // handoff moves to the next ordinary prompt, even after a restart.
            self.persist_handoffs(thread_id, run_id, plan.handoffs)
                .await
                .map_err(|e| {
                    StartError::Failed(format!("Could not defer the context handoff: {e}"))
                })?;
            return Ok(None);
        }
        Ok(Some(plan))
    }

    /// Writes handoff records (`context-handoff.updated`).
    async fn persist_handoffs(
        &self,
        thread_id: &str,
        run_id: &str,
        handoffs: Vec<Value>,
    ) -> crate::store::StoreResult<()> {
        let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
        self.write(move |tx| {
            let now = tx.now().to_owned();
            for mut handoff in handoffs {
                handoff["updatedAt"] = json!(now);
                tx.append(Draft::new(&tid, "context-handoff.updated", handoff).run(Some(&rid)))?;
            }
            Ok(())
        })
        .await
    }

    /// Reads one session's events until it closes. Ends a run the session leaves open.
    async fn pump(
        self: Arc<Self>,
        thread_id: String,
        live: Arc<LiveThread>,
        mut events: mpsc::Receiver<ProviderEvent>,
    ) {
        let mut streaming = AssistantStreaming::new(lock(&live.state).streaming_mode);
        // Held turn items whose position is taken (upstream's `reservedHeldTurnItemIds`), with ordinal.
        let mut reserved: Vec<(String, String, Option<i64>)> = Vec::new();
        // Events read ahead of the one being stored, to find continuation requests among them.
        // `None`: dealt with ahead of its turn. It still counts as taken in its place.
        let mut ahead: std::collections::VecDeque<Option<ProviderEvent>> =
            std::collections::VecDeque::new();
        // Events taken so far, and who waits for the count to reach a mark.
        let mut taken: u64 = 0;
        let mut marks: Vec<(u64, oneshot::Sender<()>)> = Vec::new();
        // After a close: what the session already sent is still stored. Then a run it left
        // open detaches; the pump ends with a process that ended, and reads on while a shared
        // one (Codex's `app-server`) still reports the session's subagents.
        let mut closing: Option<conn_provider::Closed> = None;
        // Consecutive pure event drafts already queued in `ahead` commit in one SQLite
        // transaction so bursts avoid per-event lock/WAL/thread_shell amplification.
        let mut pending_drafts: Vec<Draft> = Vec::new();
        let mut output_progress = OutputProgress::default();
        // Each event passes it as it comes in, so nothing below streams or stores a credential.
        let servers = live.tools.as_ref().map_or(&[][..], |tools| &tools.servers);
        let mut redactor = conn_provider::EventRedactor::new(servers, &self.inherited_credentials);
        loop {
            let drain = ahead.is_empty() || marks.iter().any(|(mark, _)| *mark <= taken);
            let output_next = matches!(
                ahead.front(),
                Some(Some(
                    ProviderEvent::CommandOutputDelta { .. }
                        | ProviderEvent::BackgroundTaskProgress
                ))
            );
            // An output batch needs the membership and roster published just before it.
            if !pending_drafts.is_empty() && (drain || output_next) {
                self.commit(std::mem::take(&mut pending_drafts)).await;
            }
            if !output_progress.latest.is_empty()
                && (drain || !output_next || output_progress.chunks >= LOOKAHEAD)
            {
                output_progress.flush(&self).await;
            }
            // A held snapshot is stored once its message was idle long enough. The timer
            // only runs on a clock that moves by itself; on a `ManualClock` a snapshot comes
            // due when the clock is moved, as a sleep on upstream's `TestClock`.
            let wake = streaming
                .next_idle_flush_at()
                .filter(|_| self.clock.timers_fire())
                .map(|at| {
                    let wait = at.saturating_sub(self.clock.now_millis());
                    (at, Instant::now() + Duration::from_millis(wait))
                });
            // Every event before the mark is stored: its waiter goes on.
            for (_, waiter) in marks.extract_if(.., |(mark, _)| *mark <= taken) {
                let _ = waiter.send(());
            }
            let next = match (ahead.pop_front(), wake, closing) {
                (Some(Some(event)), _, _) => Next::Event(Some(event)),
                (Some(None), _, _) => {
                    taken += 1;
                    continue;
                }
                (None, _, Some(closed)) => match events.try_recv() {
                    Ok(event) => Next::Event(Some(redactor.event(event))),
                    Err(_) if closed == conn_provider::Closed::RuntimeShared => Next::Drained,
                    Err(_) => Next::Event(None),
                },
                (None, wake, None) => {
                    let timer = async {
                        match wake {
                            Some((at, when)) => {
                                sleep_until(when).await;
                                at
                            }
                            None => std::future::pending().await,
                        }
                    };
                    tokio::select! {
                        event = events.recv() => {
                            Next::Event(event.map(|event| redactor.event(event)))
                        }
                        () = live.closed.notified() => Next::Closed,
                        () = live.stored_wanted.notified() => {
                            Next::Stored((ahead.len() + events.len()) as u64)
                        }
                        at = timer => Next::Flush(at),
                    }
                }
            };
            let event = match next {
                Next::Event(event) => event,
                Next::Closed => {
                    let closed = lock(&live.release).take();
                    closing = Some(closed.unwrap_or(conn_provider::Closed::RuntimeStopped));
                    continue;
                }
                // Everything the session sent before its close returned is stored.
                Next::Drained => {
                    closing = None;
                    if !self.shutting_down() {
                        self.end_detached_run(&thread_id, &live).await;
                    }
                    continue;
                }
                Next::Stored(waiting) => {
                    let new = lock(&live.stored_waiters).as_mut().map(std::mem::take);
                    let new = new.unwrap_or_default();
                    marks.extend(new.into_iter().map(|w| (taken + waiting, w)));
                    continue;
                }
                Next::Flush(at) => {
                    // The timer slept until `at`; the clock may read a little earlier.
                    let now = self.clock.now_millis().max(at);
                    self.commit(streaming.take_idle_flushes(now)).await;
                    continue;
                }
            };
            let Some(event) = event else {
                if !pending_drafts.is_empty() {
                    self.commit(std::mem::take(&mut pending_drafts)).await;
                }
                break;
            };
            #[cfg(test)]
            {
                if !pending_drafts.is_empty() {
                    self.commit(std::mem::take(&mut pending_drafts)).await;
                }
                self.test_pause("pump.event").await;
            }
            let event = self.capture_app_event(&live, event).await;
            taken += 1;
            // Belongs to no run, so it is stored during a shutdown too: the next start could not
            // recover it.
            let event = match event {
                ProviderEvent::Speech { message, turn_item } => {
                    self.commit(std::mem::take(&mut pending_drafts)).await;
                    live.touch(self.clock.now_millis());
                    self.store_speech(&thread_id, &live.instance, &message, &turn_item)
                        .await;
                    continue;
                }
                event => event,
            };
            // Upstream's adapters offer a continuation to `ProviderContinuationRequests`, a queue apart
            // from their event stream, and `ProviderContinuationService` dispatches it at once:
            // ahead of the events the adapter sent before it that are not stored yet. Those
            // are the ones already in the channel.
            while ahead.len() < LOOKAHEAD
                && let Ok(next) = events.try_recv()
            {
                ahead.push_back(Some(redactor.event(next)));
            }
            if let ProviderEvent::ContinuationUpdated {
                generation,
                output,
                completions,
            } = event
            {
                // A burst of streamed text only needs its newest cumulative snapshot.
                if !completions.is_empty()
                    || !matches!(ahead.front(),
                    Some(Some(ProviderEvent::ContinuationUpdated { generation: next, .. })) if next == &generation)
                {
                    self.refresh_continuation(&thread_id, &live, generation, output, completions)
                        .await;
                }
                continue;
            }
            if !self.shutting_down() {
                let mut ends = matches!(event, ProviderEvent::TurnTerminal(_));
                for at in 0..ahead.len() {
                    let request = match ahead.get_mut(at) {
                        Some(Some(ProviderEvent::TurnTerminal(_))) => {
                            ends = true;
                            continue;
                        }
                        // A voice turn's run keeps its place behind what was said, unless a turn
                        // ends before it: then a queued message would start between the two.
                        Some(Some(ProviderEvent::ContinuationRequested(request)))
                            if request.voice_turn.is_some() && !ends =>
                        {
                            continue;
                        }
                        Some(slot @ Some(ProviderEvent::ContinuationRequested(_))) => slot.take(),
                        _ => continue,
                    };
                    let Some(ProviderEvent::ContinuationRequested(request)) = request else {
                        continue;
                    };
                    if !pending_drafts.is_empty() {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                    }
                    let said = ahead.iter_mut().take(at).filter_map(|slot| match slot {
                        Some(ProviderEvent::Speech { .. }) if request.voice_turn.is_some() => {
                            slot.take()
                        }
                        _ => None,
                    });
                    for speech in said.collect::<Vec<_>>() {
                        if let ProviderEvent::Speech { message, turn_item } = speech {
                            self.store_speech(&thread_id, &live.instance, &message, &turn_item)
                                .await;
                        }
                    }
                    self.request_continuation(&thread_id, &live, request).await;
                }
            }
            // Once shutdown began, nothing else a closing session reports is stored: upstream
            // writes nothing after its runtime is interrupted, and the next start recovers the
            // live run (`restart.rs`). Stored, the close's turn end would end the run here.
            if self.shutting_down() {
                self.commit(std::mem::take(&mut pending_drafts)).await;
                if lock(&live.state).had_voice_call {
                    continue;
                }
                break;
            }
            let now = self.clock.now_millis();
            live.touch(now);
            // Snapshots that came due before this event go first, as upstream's idle tick would.
            if streaming.next_idle_flush_at().is_some_and(|at| at <= now) {
                pending_drafts.extend(streaming.take_idle_flushes(now));
            }
            streaming.set_mode(lock(&live.state).streaming_mode);
            if matches!(event, ProviderEvent::BackgroundTaskProgress) {
                output_progress.observe(&thread_id, None, now);
                continue;
            }
            // Only the observation time is checkpointed. Live bytes stay in the hub.
            if let ProviderEvent::CommandOutputDelta {
                thread_id: output_thread,
                item_id,
                chunk,
            } = &event
            {
                if !chunk.is_empty() {
                    output_progress.observe(output_thread.as_str(), Some(item_id.as_str()), now);
                }
                self.command_output
                    .append(output_thread.as_str(), item_id.as_str(), chunk);
                if let Some(tap) = &self.output_tap {
                    tap(item_id.as_str(), chunk);
                }
                continue;
            }
            // Not persisted (`ProviderEventIngestor`); it holds the idle session while any
            // provider turn has work left (`RunExecutionService` pendingBackgroundProviderTurns).
            if let ProviderEvent::BackgroundWorkUpdated {
                provider_turn_id,
                pending,
            } = &event
            {
                let mut state = lock(&live.state);
                if *pending {
                    if state.background_turns.len() < MAX_BACKGROUND_TURNS {
                        state
                            .background_turns
                            .insert(provider_turn_id.as_str().to_owned());
                    }
                } else {
                    state.background_turns.remove(provider_turn_id.as_str());
                }
                continue;
            }
            let active = live.active();
            let run_id = active.as_ref().map(|a| a.run_id.clone());
            let native_command_exit = match &event {
                ProviderEvent::NativeCommandExit { evidence, .. } => Some(*evidence),
                _ => None,
            };
            let mut translated = translate(&thread_id, active.as_ref(), event);
            if let Translated::Event(draft) = &mut translated
                && draft.event_type == "turn-item.updated"
                && matches!(
                    draft.payload["type"].as_str(),
                    Some("command_execution" | "dynamic_tool" | "file_change")
                )
            {
                let original = draft.payload.clone();
                let extracted = crate::store::cap_inline_tool_output(&mut draft.payload);
                // The cold copy is written before the event is stored, in event order, so a
                // newer copy of the same item is never overwritten by an older one.
                let mut stored_cold = extracted.is_empty();
                if !extracted.is_empty()
                    && let Some(hub) = self.turn_hub.get()
                    && let Some(item_id) = draft.payload["id"].as_str()
                    && !item_id.is_empty()
                {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
                    let pack_day = crate::cold_pack::ColdPackStore::utc_day_from_ms(now_ms);
                    let store = Arc::clone(hub.store());
                    let tid = thread_id.clone();
                    let iid = item_id.to_owned();
                    let fields = extracted.len();
                    stored_cold = matches!(
                        tokio::task::spawn_blocking(move || {
                            store.store_cold_fields(&tid, &iid, &pack_day, now_ms, &extracted)
                        })
                        .await,
                        Ok(Ok(written)) if written == fields
                    );
                }
                // Without a cold copy, keep the 128 KiB inline output rather than a preview.
                if !stored_cold {
                    draft.payload = original;
                    crate::store::cap_inline_tool_output_without_cold(&mut draft.payload);
                }
            }
            // Upstream's `ProviderEventIngestor` names the session's instance on every event it
            // stores.
            if let Translated::Event(draft)
            | Translated::ProviderTurn(_, draft)
            | Translated::Subagent(draft, _) = &mut translated
            {
                draft.provider_instance = Instance::Given(live.instance.clone());
            }
            // A session belongs to one instance, so its provider threads do too. The engine sets
            // it, as `Orchestrator.ts` builds provider threads from the run's instance.
            if let Translated::Event(draft) = &mut translated
                && draft.event_type == "provider-thread.updated"
                && draft.payload.is_object()
            {
                draft.payload["providerInstanceId"] = json!(live.instance);
                // A broken thread loads again at the next turn start (upstream forgets its load).
                if draft.payload["status"] == "error" {
                    *lock(&live.loaded_key) = None;
                }
            }
            let ended_command = match &translated {
                Translated::Event(draft)
                    if draft.event_type == "turn-item.updated"
                        && draft.payload["type"] == "command_execution"
                        && !matches!(
                            draft.payload["status"].as_str(),
                            Some("running" | "pending" | "waiting")
                        ) =>
                {
                    draft.payload["id"]
                        .as_str()
                        .map(|id| (draft.thread_id.clone(), id.to_owned()))
                }
                _ => None,
            };
            // A finished push can start new checks on the thread's watched pull requests
            // (`PullRequestSyncReactor.reopenWatchedChecks`).
            let pushed = match &translated {
                Translated::Event(draft)
                    if draft.event_type == "turn-item.updated"
                        && draft.payload["type"] == "command_execution"
                        && !matches!(
                            draft.payload["status"].as_str(),
                            Some("running" | "pending" | "waiting" | "idle")
                        )
                        && draft.payload["input"]
                            .as_str()
                            .is_some_and(crate::push::is_push_command) =>
                {
                    draft.payload["id"].as_str().map(|item| {
                        json!({
                            "type": "thread.pull-request-watch.checks-reopen",
                            // Stable per command: a repeated settlement clears an answer once.
                            "commandId": format!("server:pr-push-checks:{}:{item}", draft.thread_id),
                            "threadId": draft.thread_id,
                        })
                    })
                }
                _ => None,
            };
            if matches!(translated, Translated::Terminal { .. }) {
                self.command_output.finish_thread(&thread_id);
                self.live_preview.retire_thread(&thread_id);
            }
            if let Some(tokens) = reported_window(&translated, &thread_id) {
                let unsized_model = lock(&live.state)
                    .active
                    .as_mut()
                    .and_then(|active| active.unsized_model.take());
                if let Some((instance, model)) = unsized_model {
                    let tid = thread_id.clone();
                    let kept = self.write(move |tx| {
                        tx.keep_context_window(&tid, &instance, &model, Some(tokens))
                    });
                    if let Err(error) = kept.await {
                        eprintln!("conn-engine: could not keep a context size: {error}");
                    }
                }
            }
            match translated {
                Translated::Ignore => {}
                Translated::ProviderTurn(id, draft) => {
                    if let Some(active) = lock(&live.state).active.as_mut() {
                        active.provider_turn_id = Some(id);
                    }
                    let running = draft.payload["status"] == "running";
                    pending_drafts.push(draft);
                    if running && let Some(run_id) = &run_id {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                        self.deliver_deferred_steers(&thread_id, run_id).await;
                    }
                }
                Translated::Event(draft)
                    if draft.event_type == "turn-item.updated"
                        && draft.thread_id == thread_id
                        && matches!(
                            draft.payload["type"].as_str(),
                            Some("command_execution" | "dynamic_tool" | "subagent")
                        )
                        && run_id
                            .as_deref()
                            .zip(draft.payload["runId"].as_str())
                            .is_some_and(|(active, owner)| active != owner) =>
                {
                    if !pending_drafts.is_empty() {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                    }
                    // A wake may poll an earlier run's command again after its last output.
                    // A native exit can also correct that command's earlier sparse completion.
                    let provider_thread = lock(&live.state)
                        .provider_thread
                        .as_ref()
                        .map(|thread| thread.id.as_str().to_owned());
                    if !self
                        .commit_inherited_background_item(
                            draft,
                            provider_thread,
                            native_command_exit,
                        )
                        .await
                    {
                        continue;
                    }
                }
                Translated::Event(draft) => {
                    let live_item_meta = (draft.event_type == "turn-item.updated")
                        .then(|| {
                            let item_type = draft.payload["type"].as_str()?;
                            if !matches!(item_type, "assistant_message" | "reasoning") {
                                return None;
                            }
                            let item_id = draft.payload["id"].as_str()?.to_owned();
                            if item_id.is_empty() {
                                return None;
                            }
                            let streaming_flag = draft.payload["streaming"] == true;
                            let run = draft.payload["runId"].as_str().map(str::to_owned);
                            let text = draft.payload["text"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            Some((
                                draft.thread_id.clone(),
                                item_id,
                                run,
                                item_type.to_owned(),
                                streaming_flag,
                                text,
                            ))
                        })
                        .flatten();
                    let held_item = (draft.event_type == "turn-item.updated"
                        && draft.payload["streaming"] == true)
                        .then(|| {
                            (
                                draft.thread_id.clone(),
                                draft.payload["id"].as_str().unwrap_or_default().to_owned(),
                            )
                        });
                    // Tap streaming assistant/reasoning items into the ephemeral in-memory
                    // live preview hub BEFORE `AssistantStreaming` paragraph filtering.
                    // Never changes durable commits or `Turn`-mode suppression.
                    if let Some((tid, iid, run, item_type, true, text)) = &live_item_meta
                        && streaming.mode() != crate::streaming::ResponseStreamingMode::Turn
                        && !text.is_empty()
                    {
                        let ordinal = if let Some((_, _, ord)) =
                            reserved.iter().find(|(t, i, _)| t == tid && i == iid)
                        {
                            *ord
                        } else {
                            if !pending_drafts.is_empty() {
                                self.commit(std::mem::take(&mut pending_drafts)).await;
                            }
                            let ord = self.reserve_position(tid, iid).await;
                            if reserved.len() >= crate::streaming::MAX_TRACKS {
                                reserved.remove(0);
                            }
                            reserved.push((tid.clone(), iid.clone(), ord));
                            ord
                        };
                        let mut shell = draft.payload.clone();
                        if let Some(obj) = shell.as_object_mut() {
                            obj.insert("text".to_owned(), Value::String(String::new()));
                            if let Some(ord) = ordinal
                                && obj.get("ordinal").is_none_or(Value::is_null)
                            {
                                obj.insert("ordinal".to_owned(), json!(ord));
                            }
                        }
                        self.live_preview.update(
                            tid,
                            iid,
                            run.clone(),
                            item_type,
                            ordinal,
                            shell,
                            text,
                        );
                    }
                    let retire_settled = live_item_meta
                        .as_ref()
                        .filter(|(_, _, _, _, is_streaming, _)| !*is_streaming)
                        .map(|(tid, iid, _, _, _, _)| (tid.clone(), iid.clone()));
                    match streaming.filter(draft, self.clock.now_millis()) {
                        Some(draft) => {
                            pending_drafts.push(draft);
                            if let Some((tid, iid)) = retire_settled {
                                self.commit(std::mem::take(&mut pending_drafts)).await;
                                self.live_preview.retire_item(&tid, &iid);
                            }
                        }
                        // Held text writes nothing, so its item would take a position only
                        // when written, behind every item that began after it.
                        None => {
                            if let Some(key) = held_item
                                && !key.1.is_empty()
                                && !reserved.iter().any(|(t, i, _)| t == &key.0 && i == &key.1)
                            {
                                if !pending_drafts.is_empty() {
                                    self.commit(std::mem::take(&mut pending_drafts)).await;
                                }
                                let ord = self.reserve_position(&key.0, &key.1).await;
                                if reserved.len() >= crate::streaming::MAX_TRACKS {
                                    reserved.remove(0);
                                }
                                reserved.push((key.0, key.1, ord));
                            }
                        }
                    }
                }
                Translated::CreateThread(thread, create_only) => {
                    if !pending_drafts.is_empty() {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                    }
                    self.create_provider_thread(thread, &live.instance, create_only)
                        .await;
                }
                Translated::Subagent(draft, subagent) => {
                    pending_drafts.push(draft);
                    self.commit(std::mem::take(&mut pending_drafts)).await;
                    self.sync_subagent_thread_model(subagent, &live.instance)
                        .await;
                }
                Translated::Steer {
                    message_id,
                    status,
                    at_prompt_start,
                } => {
                    if !pending_drafts.is_empty() {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                    }
                    self.steer_updated(&thread_id, message_id, status, at_prompt_start)
                        .await;
                }
                Translated::SteerDeclined { run_id, message_id } => {
                    if !pending_drafts.is_empty() {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                    }
                    self.steer_declined(&thread_id, run_id, message_id).await;
                }
                Translated::Continuation(request) => {
                    if !pending_drafts.is_empty() {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                    }
                    self.request_continuation(&thread_id, &live, *request).await;
                }
                Translated::VoiceTurnTaken(turn) => {
                    if !pending_drafts.is_empty() {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                    }
                    self.drop_voice_run(&thread_id, turn).await;
                }
                Translated::Terminal {
                    status,
                    failure,
                    retry,
                    broken,
                    reason,
                    end,
                } => {
                    if !pending_drafts.is_empty() {
                        self.commit(std::mem::take(&mut pending_drafts)).await;
                    }
                    // The root run's messages are closed; none of its text is flushed later.
                    streaming.forget_thread(&thread_id);
                    reserved.retain(|(tid, _, _)| *tid != thread_id);
                    if let Some(run_id) = run_id {
                        live.take_active();
                        #[cfg(test)]
                        {
                            let pause = lock(&self.worker_hooks).terminal_pause.take();
                            if let Some((paused, release)) = pause {
                                let _ = paused.send(());
                                let _ = release.await;
                            }
                        }
                        let failure = oom_failure(&thread_id, status, failure).await;
                        let failure = failure.map(|detail| RunFailure { detail, retry });
                        self.end_run(&thread_id, &run_id, status, failure, reason, end)
                            .await;
                        if broken {
                            self.mark_thread_broken(&thread_id, &run_id).await;
                        }
                    }
                }
            }
            if let Some((owner, item)) = ended_command {
                if let Some(rest) = redactor.finish(&owner, &item) {
                    self.command_output.append(&owner, &item, &rest);
                }
                self.command_output.finish(&owner, &item);
            }
            if let Some(command) = pushed {
                if !pending_drafts.is_empty() {
                    self.commit(std::mem::take(&mut pending_drafts)).await;
                }
                if let Err(e) = self.dispatch_value(command).await {
                    eprintln!("conn-engine: could not reopen watched checks after a push: {e}");
                }
            }
        }
        drop(marks);
        lock(&live.stored_waiters).take();
        // A session that ended on its own (its process exited), still the thread's current
        // one or one a fresh run moved aside: its native subagents died with it. A closed or
        // replaced session is handled by `release`, which knows whether the process ended.
        let owned = lock(&self.live)
            .get(&thread_id)
            .is_some_and(|current| Arc::ptr_eq(current, &live))
            || lock(&self.detached)
                .iter()
                .any(|(_, detached)| Arc::ptr_eq(detached, &live));
        if owned && live.background_tasks_end_with_process && !self.shutting_down() {
            // Before the run ends, so its end does not fail their open items.
            self.end_released_subagents(&thread_id, &live.provider_session_id, self.now_ms())
                .await;
        }
        if !self.shutting_down() {
            self.end_detached_run(&thread_id, &live).await;
        }
        let removed = {
            let mut map = lock(&self.live);
            map.get(&thread_id)
                .is_some_and(|current| Arc::ptr_eq(current, &live))
                && map.remove(&thread_id).is_some()
        };
        // During shutdown `close_all_sessions` owns the detached ones and closes them.
        let mut left_detached = false;
        if !self.shutting_down() {
            let mut detached = lock(&self.detached);
            let before = detached.len();
            detached.retain(|(_, entry)| !Arc::ptr_eq(entry, &live));
            left_detached = detached.len() < before;
        }
        // Either way its folder may be free now.
        if (removed || left_detached) && !self.shutting_down() {
            self.session_ended(&live);
            self.session_released();
        }
    }

    fn session_ended(&self, live: &LiveThread) {
        if let (Some(host), Some(tools)) = (&self.host, &live.tools) {
            host.session_ended(&tools.key);
        }
    }

    /// A session left `live` or `detached`: its folder no longer holds a worktree (upstream's cleanup
    /// wakes on `provider-session.updated` stopped).
    fn session_released(&self) {
        if let Some(host) = &self.host {
            host.session_released();
        }
    }

    /// `app_thread.created`: the child thread a subagent's rows are written to. Created once;
    /// a provider that announces it again changes nothing.
    async fn create_provider_thread(&self, thread: Value, instance: &str, create_only: bool) {
        let instance = instance.to_owned();
        let Some(id) = thread["id"].as_str().map(str::to_owned) else {
            return;
        };
        let result = self
            .write(move |tx| {
                if let Some(mut existing) = tx.thread(&id)? {
                    if !create_only
                        && thread["titleRenamed"] == true
                        && thread["title"].is_string()
                        && existing["title"] != thread["title"]
                    {
                        existing["title"] = thread["title"].clone();
                        existing["titleRenamed"] = true.into();
                        existing["updatedAt"] = tx.now().into();
                        tx.append(
                            Draft::new(&id, "thread.metadata-updated", existing)
                                .provider_instance(Some(&instance)),
                        )?;
                    }
                } else {
                    tx.append(
                        Draft::new(&id, "thread.created", thread)
                            .provider_instance(Some(&instance)),
                    )?;
                }
                Ok(())
            })
            .await;
        if let Err(e) = result {
            eprintln!("conn-engine: could not create a provider thread: {e}");
        }
    }

    /// `syncSubagentThreadModel` (`ProviderEventIngestor`): a provider reveals a native
    /// subagent's model late, and its child thread takes it.
    async fn sync_subagent_thread_model(&self, subagent: Value, instance: &str) {
        let instance = instance.to_owned();
        if subagent["origin"] != "provider_native" {
            return;
        }
        let Some(child) = subagent["childThreadId"].as_str().map(str::to_owned) else {
            return;
        };
        let model = subagent["model"].as_str().map(str::to_owned);
        let selection = subagent
            .get("modelSelection")
            .filter(|s| s.is_object())
            .cloned();
        if model.is_none() && selection.is_none() {
            return;
        }
        let result = self
            .write(move |tx| {
                let Some(mut thread) = tx.thread(&child)? else {
                    return Ok(());
                };
                let current = thread["modelSelection"].clone();
                let reported = match (selection, model) {
                    (Some(selection), _) => selection,
                    (None, Some(model)) if current["model"] != model.as_str() => {
                        json!({"instanceId": current["instanceId"], "model": model})
                    }
                    _ => current.clone(),
                };
                if reported == current {
                    return Ok(());
                }
                thread["modelSelection"] = reported;
                thread["updatedAt"] = json!(tx.now());
                tx.append(
                    Draft::new(&child, "thread.model-selection-updated", thread)
                        .provider_instance(Some(&instance)),
                )?;
                Ok(())
            })
            .await;
        if let Err(e) = result {
            eprintln!("conn-engine: could not update a subagent thread's model: {e}");
        }
    }

    /// `steer.updated`: the steered message's turn item takes the provider's status, as
    /// `ProviderEventIngestor` does; only a pending or completed item changes.
    #[cfg(test)]
    pub(crate) async fn steer_updated_for_test(
        &self,
        thread_id: &str,
        message_id: String,
        status: &'static str,
        at_prompt_start: bool,
    ) {
        self.steer_updated(thread_id, message_id, status, at_prompt_start)
            .await;
    }

    #[cfg(test)]
    pub(crate) async fn end_run_for_test(
        self: &Arc<Self>,
        thread_id: &str,
        run_id: &str,
        status: &'static str,
    ) {
        if let Some(live) = self.live_thread(thread_id) {
            live.take_active();
        }
        self.end_run(thread_id, run_id, status, None, None, RunEnd::Settled)
            .await;
    }

    async fn steer_updated(
        &self,
        thread_id: &str,
        message_id: String,
        status: &'static str,
        at_prompt_start: bool,
    ) {
        let tid = thread_id.to_owned();
        let result = self
            .write(move |tx| {
                let item_id = format!("turn-item:{message_id}");
                let Some(mut item) = tx.entity(&tid, "turnItems", &item_id)? else {
                    return Ok(());
                };
                if !is_steer_item(&item)
                    || !(item["status"] == "pending" || item["status"] == "completed")
                    || (item["status"] == status && !(at_prompt_start && status == "completed"))
                {
                    return Ok(());
                }
                let now = tx.now().to_owned();
                item["status"] = json!(status);
                item["completedAt"] = if status == "pending" {
                    Value::Null
                } else {
                    json!(now)
                };
                item["updatedAt"] = json!(now);
                let run = item["runId"].as_str().map(str::to_owned);
                let node = item["nodeId"].as_str().map(str::to_owned);
                tx.append(
                    Draft::new(&tid, "turn-item.updated", item)
                        .run(run.as_deref())
                        .node(node.as_deref())
                        .reposition_ordinal(at_prompt_start && status == "completed"),
                )?;
                Ok(())
            })
            .await;
        if let Err(e) = result {
            eprintln!("conn-engine: could not record a steer: {e}");
        }
    }

    /// `steer.declined`: the provider refused or failed a steer after `steer_turn` returned
    /// `Ok`. The message is queued after the run it targeted, as [`Self::steer`] does when
    /// `steer_turn` fails, so it is delivered on the next turn instead of being lost.
    async fn steer_declined(self: &Arc<Self>, thread_id: &str, run_id: String, message_id: String) {
        let (tid, rid, mid) = (thread_id.to_owned(), run_id.clone(), message_id.clone());
        let state = self
            .db(move |store| {
                let message = store
                    .read_steer_state(&tid, &mid, "")
                    .map(|(message, _)| message)
                    .map_err(|(e, _)| e)?;
                let item_id = format!("turn-item:{mid}");
                let still_on_run = store
                    .reader()
                    .entity(&tid, "turnItems", &item_id)?
                    .is_none_or(|item| item["runId"].as_str() == Some(rid.as_str()));
                let attempt =
                    crate::store::Store::latest_steer_attempt(store.raw(), &tid, &rid, &mid)?;
                Ok::<_, String>((message, still_on_run, attempt))
            })
            .await;
        let (message, still_on_run, (attempt_id, model_selection)) = match state {
            Ok((Some(message), still_on_run, attempt)) => (message, still_on_run, attempt),
            Ok((None, _, _)) => {
                eprintln!(
                    "conn-engine: declined steer message does not exist (thread_id={thread_id}, run_id={run_id}, message_id={message_id})"
                );
                return;
            }
            Err(e) => {
                eprintln!(
                    "conn-engine: could not read declined steer message (thread_id={thread_id}, run_id={run_id}, message_id={message_id}): {e}"
                );
                return;
            }
        };
        if !still_on_run {
            return;
        }
        let fallback_command_id =
            steer_fallback_command_id(&run_id, &message_id, attempt_id.as_deref());
        let command = steer_follow_up_command(
            thread_id,
            &run_id,
            &message_id,
            &fallback_command_id,
            &message,
            model_selection,
        );
        if let Err(e) = self.dispatch_value(command).await {
            eprintln!(
                "conn-engine: could not queue declined steer (thread_id={thread_id}, run_id={run_id}, message_id={message_id}): {e}"
            );
        }
    }

    /// Only the original session can update its offer. An edit detaches it.
    async fn refresh_continuation(
        &self,
        thread_id: &str,
        live: &LiveThread,
        generation: String,
        output: String,
        completions: Vec<conn_provider::BackgroundCompletion>,
    ) {
        let tid = thread_id.to_owned();
        let session = live.provider_session_id.clone();
        let id = format!("message:provider-continuation:{generation}");
        let result = self
            .write(move |tx| {
                let Some(mut message) = tx.entity(&tid, "messages", &id)? else {
                    return Ok(());
                };
                let origin = &mut message["providerContinuation"];
                if origin["generation"] != generation || origin["providerSessionId"] != session {
                    return Ok(());
                }
                if !output.is_empty() || !completions.is_empty() {
                    origin["hasEvidence"] = json!(true);
                }
                if !output.is_empty() {
                    origin["output"] = json!(output);
                }
                if let Some(reports) = origin["completions"].as_array_mut() {
                    for report in completions {
                        reports.retain(|r| r["taskId"] != report.task_id);
                        if reports.len() >= 256 {
                            reports.remove(0);
                        }
                        reports.push(json!(report));
                    }
                }
                let rid = message["runId"].as_str().unwrap_or_default().to_owned();
                if tx.entity(&tid, "runs", &rid)?.is_some_and(|run| {
                    matches!(
                        run["status"].as_str(),
                        Some("queued" | "starting" | "running")
                    )
                }) {
                    message["updatedAt"] = json!(tx.now());
                    tx.append(Draft::new(&tid, "message.updated", message).run(Some(&rid)))?;
                }
                Ok(())
            })
            .await;
        if let Err(e) = result {
            eprintln!("conn-engine: could not refresh a queued wake: {e}");
        }
    }

    /// `continuation.requested`: a queued agent message whose run starts the provider's
    /// continuation turn (`ProviderContinuationService`), so it runs after any active run.
    /// A settled thread takes none: the request is dropped, not kept for later.
    async fn request_continuation(
        self: &Arc<Self>,
        thread_id: &str,
        live: &LiveThread,
        request: conn_provider::ContinuationRequest,
    ) {
        if let Some(turn) = request.voice_turn {
            return self.request_voice_turn(thread_id, live, turn).await;
        }
        let conn_provider::ContinuationRequest {
            provider_thread_id,
            detail,
            notification,
            delivery,
            ..
        } = request;
        let id = thread_id.to_owned();
        match self.read(move |store| store.thread(&id)).await {
            Ok(Some(thread)) if crate::is_settled(&thread) => return,
            // The dispatch below decides, and reports what is wrong.
            _ => {}
        }
        // Save the notice, the provider's visible output and the command results together.
        // Never reconstruct a wake by reading another process's current buffer.
        let mut text = detail.unwrap_or_default();
        let mut origin = json!({
            "providerInstanceId": live.instance,
            "providerThreadId": provider_thread_id,
            "providerSessionId": live.provider_session_id,
        });
        let has_delivery = delivery.is_some();
        let creation_source = match delivery {
            Some(conn_provider::ContinuationDelivery::MessageText) => "server",
            Some(conn_provider::ContinuationDelivery::LiveReplay {
                generation,
                output,
                completions,
            }) => {
                let has_evidence = !text.is_empty()
                    || output.as_deref().is_some_and(|o| !o.is_empty())
                    || !completions.is_empty()
                    || notification.is_some();
                origin["generation"] = json!(generation);
                origin["hasEvidence"] = json!(has_evidence);
                if let Some(output) = output {
                    origin["output"] = json!(output);
                }
                origin["completions"] = json!(completions);
                if text.is_empty() {
                    text = notification
                        .as_ref()
                        .and_then(|n| n["summary"].as_str())
                        .unwrap_or("Background activity updated.")
                        .to_owned();
                }
                "provider"
            }
            None => "provider",
        };
        let suffix = origin["generation"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(crate::time::unique_suffix);
        let message_id = format!("message:provider-continuation:{suffix}");
        let command = json!({
            "type": "message.dispatch",
            "commandId": format!("provider-continuation:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "text": if text.is_empty() { "Background task completed." } else { &text },
            "providerContinuation": has_delivery.then_some(origin),
            // The provider's notice, else `ProviderContinuationService`'s default.
            "notification": notification.unwrap_or_else(|| json!({
                "source": {"kind": "background_task"},
                "outcome": "updated",
                "summary": "Background activity updated",
            })),
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": creation_source,
        });
        if let Err(e) = self.dispatch_value(command).await {
            eprintln!("conn-engine: could not start a continuation turn: {e}");
        }
    }

    /// Takes the next position for a held turn item (upstream's `TurnItemPositionStore.allocate`).
    async fn reserve_position(&self, thread_id: &str, item_id: &str) -> Option<i64> {
        let (tid, iid) = (thread_id.to_owned(), item_id.to_owned());
        match self
            .write(move |tx| tx.reserve_turn_item_position(&tid, &iid))
            .await
        {
            Ok(ord) => ord,
            Err(e) => {
                eprintln!("conn-engine: could not reserve a turn item position: {e}");
                None
            }
        }
    }

    /// Route inherited work to its original run. A structured native command exit can
    /// correct a sparse terminal update from that same turn and tool call.
    async fn commit_inherited_background_item(
        self: &Arc<Self>,
        mut draft: Draft,
        provider_thread: Option<String>,
        native_command_exit: Option<conn_provider::NativeCommandEvidence>,
    ) -> bool {
        let Some(provider_thread) = provider_thread else {
            return false;
        };
        let result = self
            .write(move |tx| {
                let item = &draft.payload;
                let (Some(id), Some(run_id), Some(native_thread)) = (
                    item["id"].as_str(),
                    item["runId"].as_str(),
                    item["providerThreadId"].as_str(),
                ) else {
                    return Ok(false);
                };
                let Some(previous) = tx.entity(&draft.thread_id, "turnItems", id)? else {
                    return Ok(false);
                };
                if previous["runId"] != item["runId"]
                    || previous["type"] != item["type"]
                    || previous["providerThreadId"] != item["providerThreadId"]
                {
                    return Ok(false);
                }
                let open = matches!(
                    previous["status"].as_str(),
                    Some("pending" | "running" | "waiting")
                );
                if let Some(evidence) = native_command_exit {
                    if !is_grok_command_correction(&previous, item, evidence, open) {
                        return Ok(false);
                    }
                } else if !open {
                    return Ok(false);
                }
                if native_thread != provider_thread {
                    // A native subagent item lives on the parent timeline but identifies the
                    // child's provider thread. Its spawning run identifies the parent session.
                    if item["type"] != "subagent"
                        || !item["childThreadId"].is_string()
                        || previous["childThreadId"] != item["childThreadId"]
                        || !tx
                            .entity(&draft.thread_id, "runs", run_id)?
                            .is_some_and(|owner| {
                                owner["providerThreadId"].as_str() == Some(provider_thread.as_str())
                            })
                    {
                        return Ok(false);
                    }
                }
                draft.run_id = Some(run_id.to_owned());
                if let Some(evidence) = native_command_exit {
                    if let Some(code) = evidence.exit_code.or_else(|| previous["exitCode"].as_i64())
                    {
                        draft.payload["exitCode"] = json!(code);
                    }
                    let old = previous["output"].as_str().unwrap_or_default();
                    let new = draft.payload["output"].as_str().unwrap_or_default();
                    if evidence.output == conn_provider::NativeCommandOutput::Absent
                        || new.is_empty()
                        || (previous["status"] == draft.payload["status"] && old.starts_with(new))
                    {
                        if let Some(old) = previous.get("output") {
                            draft.payload["output"] = old.clone();
                        } else if let Some(row) = draft.payload.as_object_mut() {
                            row.remove("output");
                        }
                    }
                }
                tx.append(draft)?;
                Ok(true)
            })
            .await;
        match result {
            Ok(stored) => stored,
            Err(error) => {
                eprintln!("conn-engine: could not record an inherited turn item: {error}");
                false
            }
        }
    }

    async fn commit(self: &Arc<Self>, drafts: Vec<Draft>) {
        if drafts.is_empty() {
            return;
        }
        let written = self
            .write(move |tx| {
                let mut settled = Vec::new();
                let mut effects = Vec::new();
                for draft in drafts {
                    if crate::families::settles_child_work(tx, &draft)?
                        && !settled.contains(&draft.thread_id)
                    {
                        settled.push(draft.thread_id.clone());
                    }
                    let request = match draft.event_type {
                        "runtime-request.updated" => draft.payload["id"].as_str(),
                        "turn-item.updated" if draft.payload["type"] == "user_input_request" => {
                            draft.payload["requestId"].as_str()
                        }
                        _ => None,
                    }
                    .map(|id| (draft.thread_id.clone(), id.to_owned()));
                    tx.append(draft)?;
                    if let Some((thread_id, id)) = request {
                        effects.extend(crate::families::on_child_request(tx, &thread_id, &id)?);
                    }
                }
                // `Orchestrator.ts:16085`: work a child's task waited on ended with no run update,
                // so its end is where the task can settle.
                for thread_id in settled {
                    effects.extend(crate::families::finalize_tasks(tx, &thread_id)?);
                }
                tx.enqueue(None, &effects)
            })
            .await;
        if let Err(e) = written {
            eprintln!("conn-engine: could not record provider events: {e}");
        }
    }

    pub(crate) async fn interrupt(self: Arc<Self>, thread_id: String, run_id: String) {
        let live = self.live_thread(&thread_id);
        let target = live.as_ref().and_then(|live| {
            let state = lock(&live.state);
            let active = state.active.as_ref().filter(|a| a.run_id == run_id)?;
            Some((
                state.provider_thread.clone()?,
                active.provider_turn_id.clone()?,
            ))
        });
        if let (Some(live), Some((provider_thread, provider_turn_id))) = (&live, target) {
            let interrupted = live
                .session
                .interrupt_turn(InterruptInput {
                    provider_thread,
                    provider_turn_id,
                })
                .await;
            match interrupted {
                // The provider reports the end with a terminal event.
                Ok(()) => return,
                // The agent may still run: settling here would end a run that is not over.
                // The Stop shows as unresponsive and the user decides with Force stop
                // (`EffectWorker.ts`, `thread.interrupt.unresponsive`).
                Err(conn_provider::ProviderError::InterruptTimeout { .. }) => {
                    let (tid, rid) = (thread_id.clone(), run_id.clone());
                    if let Err(e) = self
                        .write(move |tx| crate::commands::mark_stop_unresponsive(tx, &tid, &rid))
                        .await
                    {
                        eprintln!("conn-engine: could not mark a Stop unresponsive: {e}");
                    }
                    return;
                }
                Err(_) => {}
            }
        }
        // The provider may have ended the turn already: the pump takes the active turn before it
        // stores that end. What the provider reported decides, so it is stored first.
        if let Some(live) = &live {
            self.stored(live).await;
        }
        // No provider turn to stop: end the run here, and drop a session that may still run it.
        if let Some(live) = live
            && live.active().is_some_and(|a| a.run_id == run_id)
        {
            live.take_active();
            self.close_session(&thread_id).await;
        }
        self.end_run(
            &thread_id,
            &run_id,
            "interrupted",
            None,
            None,
            RunEnd::Settled,
        )
        .await;
    }

    /// Stop with no active run (`ProviderTurnControlService.interrupt` on a settled turn):
    /// the live session gets the run's provider thread and its latest provider turn, and ends
    /// the background work it holds. With no live session nothing runs anymore.
    pub(crate) async fn stop_background_work(self: Arc<Self>, thread_id: String, run_id: String) {
        let Some(live) = self.live_thread(&thread_id) else {
            return;
        };
        if live.active().is_some() {
            return;
        }
        let (tid, rid) = (thread_id.clone(), run_id);
        let target = self
            .db(move |store| -> Result<Option<(Value, Value)>, String> {
                let tx = store.tx()?;
                let Some(run) = tx.entity(&tid, "runs", &rid)? else {
                    tx.rollback();
                    return Ok(None);
                };
                let provider_thread_id = run["providerThreadId"].clone();
                let provider_thread = tx
                    .entities(&tid, "providerThreads")?
                    .into_iter()
                    .find(|pt| pt["id"] == provider_thread_id);
                let turn = tx
                    .entities(&tid, "providerTurns")?
                    .into_iter()
                    .filter(|t| t["providerThreadId"] == provider_thread_id)
                    .max_by_key(|t| t["ordinal"].as_u64().unwrap_or(0));
                tx.rollback();
                Ok(provider_thread.zip(turn))
            })
            .await
            .ok()
            .flatten();
        let Some((provider_thread, turn)) = target else {
            return;
        };
        let (Ok(provider_thread), Ok(provider_turn_id)) =
            (from_json(provider_thread), from_json(turn["id"].clone()))
        else {
            return;
        };
        if let Err(e) = live
            .session
            .stop_background_work(InterruptInput {
                provider_thread,
                provider_turn_id,
            })
            .await
        {
            eprintln!("conn-engine: the provider did not stop its background work: {e}");
        }
    }

    /// `ProviderTurnControlService.applyModelSelection`: only a running provider turn on the
    /// live session gets the selection. A provider that cannot apply it live keeps it for the
    /// next turn, which carries the thread's selection anyway.
    pub(crate) async fn apply_model_selection(&self, thread_id: &str, selection: Value) {
        let Some(live) = self.live_thread(thread_id) else {
            return;
        };
        let provider_thread = {
            let state = lock(&live.state);
            let running = state
                .active
                .as_ref()
                .is_some_and(|a| a.provider_turn_id.is_some());
            match (&state.provider_thread, running) {
                (Some(thread), true) => thread.clone(),
                _ => return,
            }
        };
        let selection: conn_contract::ModelSelection = match from_json(selection) {
            Ok(selection) => selection,
            Err(e) => {
                eprintln!("conn-engine: a model selection does not decode: {e}");
                return;
            }
        };
        match live
            .session
            .apply_model_selection(provider_thread, selection)
            .await
        {
            Ok(()) | Err(conn_provider::ProviderError::Unsupported { .. }) => {}
            Err(e) => eprintln!("conn-engine: the provider did not take the model change: {e}"),
        }
    }

    /// Turns the messages that waited for this run's provider turn into steers, in queue order.
    async fn deliver_deferred_steers(self: &Arc<Self>, thread_id: &str, run_id: &str) {
        let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
        let waiting = self
            .db(move |store| -> Result<Vec<String>, String> {
                let tx = store.tx()?;
                let runs = crate::commands::queued_runs(&tx, &tid);
                tx.rollback();
                Ok(runs?
                    .into_iter()
                    .filter(|r| r["steerWhenReadyRunId"] == rid.as_str())
                    .filter_map(|r| r["id"].as_str().map(str::to_owned))
                    .collect())
            })
            .await
            .unwrap_or_default();
        for queued in waiting {
            let command = json!({
                "type": "queued-message.promote-to-steer",
                "commandId": format!("steer-when-ready:{queued}"),
                "threadId": thread_id,
                "queuedRunId": queued,
                "targetRunId": run_id,
            });
            if let Err(e) = self.dispatch_value(command).await {
                eprintln!("conn-engine: a waiting steer stays queued: {e}");
            }
        }
    }

    /// Fail-closed ownership check for steer delivery: only `Ok(true)` counts as owned.
    /// Transient SQLite `BUSY`/`LOCKED` returns [`SteerOwnership::Busy`] so callers can retry
    /// with backoff; permanent read errors and lost leases return [`SteerOwnership::Lost`].
    async fn steer_owns_store(&self) -> SteerOwnership {
        if self.engine_dropped.load(Ordering::SeqCst) {
            return SteerOwnership::Lost("engine dropped".into());
        }
        #[cfg(test)]
        if std::mem::take(&mut lock(&self.worker_hooks).steer_owns_fault) {
            return SteerOwnership::Lost("store: injected ownership read fault".into());
        }
        let (result, locked) = self
            .db(|store| crate::store::capture_sqlite_lock(|| store.owns_store()))
            .await;
        #[cfg(test)]
        {
            let pause = lock(&self.worker_hooks).steer_after_owns_read_pause.take();
            if let Some((paused, release)) = pause {
                let _ = paused.send(());
                let _ = release.await;
            }
        }
        match result {
            Ok(true) => SteerOwnership::Owned,
            Ok(false) => SteerOwnership::Lost("store lease lost".into()),
            Err(e) if locked => SteerOwnership::Busy(e),
            Err(e) => SteerOwnership::Lost(e),
        }
    }

    /// Whether a steer retry loop may continue retrying after a transient SQLite lock: stops
    /// immediately once shutdown has begun (`begin_shutdown` or `shutdown`) or ownership is lost.
    async fn can_retry_steer(&self) -> bool {
        if self.shutting_down.load(Ordering::Acquire) {
            return false;
        }
        match self.steer_owns_store().await {
            SteerOwnership::Owned | SteerOwnership::Busy(_) => true,
            SteerOwnership::Lost(_) => false,
        }
    }

    /// Verifies right before calling `steer_turn` or dispatching fallback that `shutdown()` has
    /// not entered and this engine still holds the durable store lease (fail-closed; retries
    /// transient SQLite `BUSY`/`LOCKED` on the epoch read until shutdown or ownership loss).
    async fn verify_steer_delivery_open(&self) -> Result<(), String> {
        let mut failures = 0u32;
        loop {
            if self.shutdown_entered.load(Ordering::Acquire) {
                return Err("shutdown entered".into());
            }
            if self.engine_dropped.load(Ordering::Acquire) {
                return Err("engine dropped".into());
            }
            match self.steer_owns_store().await {
                SteerOwnership::Owned => {
                    if self.shutdown_entered.load(Ordering::Acquire) {
                        return Err("shutdown entered".into());
                    }
                    if self.engine_dropped.load(Ordering::Acquire) {
                        return Err("engine dropped".into());
                    }
                    return Ok(());
                }
                SteerOwnership::Lost(reason) => return Err(reason),
                SteerOwnership::Busy(error) => {
                    failures += 1;
                    if !self.wait_steer_retry(failures).await {
                        return Err(format!(
                            "shutdown or ownership loss while verifying lease: {error}"
                        ));
                    }
                }
            }
        }
    }

    /// Waits for `settle_backoff(failures)`, waking immediately on `begin_shutdown()`,
    /// `shutdown()`, or `Drop`, and verifies [`Self::can_retry_steer`] both before sleeping and
    /// after waking.
    async fn wait_steer_retry(&self, failures: u32) -> bool {
        let shutdown_notified = self.shutdown_wake.notified();
        tokio::pin!(shutdown_notified);
        shutdown_notified.as_mut().enable();
        if !self.can_retry_steer().await {
            return false;
        }
        #[cfg(test)]
        if let Some(entered) = lock(&self.worker_hooks).steer_backoff_entered.take() {
            let _ = entered.send(());
        }
        tokio::select! {
            () = tokio::time::sleep(crate::effect_worker::settle_backoff(failures)) => {}
            () = &mut shutdown_notified => {}
        }
        self.can_retry_steer().await
    }

    /// Delivers a steer to the running provider turn. When the provider declines or the turn
    /// already ended, the message goes to the queue instead (`EffectWorker.ts` follow-up).
    pub(crate) async fn steer(
        self: Arc<Self>,
        thread_id: String,
        run_id: String,
        message_id: String,
        attempt_id: Option<String>,
        command_id: Option<String>,
        model_selection: Option<Value>,
    ) -> Result<(), String> {
        let attempt_id = attempt_id
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| crate::attention::ulid(self.clock.now_millis()));
        let fallback_command_id = format!("command:steer-follow-up-attempt:{attempt_id}");
        let origin_command = command_id.as_deref().unwrap_or("");

        let mut read_failures = 0u32;
        let (message, fallback_receipt) = loop {
            #[cfg(test)]
            let (inject_read_fault, inject_read_busy) = {
                let mut hooks = lock(&self.worker_hooks);
                let fault = std::mem::take(&mut hooks.steer_read_fault);
                let busy = if hooks.steer_read_busy_faults > 0 {
                    hooks.steer_read_busy_faults -= 1;
                    true
                } else {
                    false
                };
                (fault, busy)
            };
            let (tid, mid, fcid) = (
                thread_id.clone(),
                message_id.clone(),
                fallback_command_id.clone(),
            );
            let state = self
                .db(move |store| {
                    #[cfg(test)]
                    if inject_read_fault {
                        return Err(("store: injected steer message read fault".into(), false));
                    }
                    #[cfg(test)]
                    if inject_read_busy {
                        let busy = rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                            Some("injected transient steer read busy".into()),
                        );
                        let (res, locked) = crate::store::capture_sqlite_lock(|| {
                            Err::<(Option<Value>, Option<crate::store::Receipt>), String>(
                                crate::store::err(busy),
                            )
                        });
                        return res.map_err(|e| (e, locked));
                    }
                    store.read_steer_state(&tid, &mid, &fcid)
                })
                .await;
            match state {
                Ok(state) => break state,
                Err((e, true)) => {
                    if !self.can_retry_steer().await {
                        return Err(format!(
                            "steer aborted during shutdown or ownership loss while reading message (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}): {e}"
                        ));
                    }
                    #[cfg(test)]
                    if let Some(busy) = lock(&self.worker_hooks).steer_busy.take() {
                        let _ = busy.send(());
                    }
                    read_failures += 1;
                    eprintln!(
                        "conn-engine: transient store lock reading steer message, retrying (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}): {e}"
                    );
                    if !self.wait_steer_retry(read_failures).await {
                        return Err(format!(
                            "steer aborted during shutdown or ownership loss after read backoff (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}): {e}"
                        ));
                    }
                }
                Err((e, false)) => {
                    let detail = format!(
                        "could not read steer message (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}): {e}"
                    );
                    eprintln!("conn-engine: {detail}");
                    return Err(detail);
                }
            }
        };

        // Replay guard: if this attempt's fallback receipt is already committed (or permanently
        // refused), never re-call `steer_turn`, or a provider that now accepts steers would
        // double-deliver alongside the already-queued follow-up run.
        if let Some(receipt) = fallback_receipt {
            return match receipt.refusal {
                None => Ok(()),
                Some(refusal) => {
                    let detail = format!(
                        "declined steer fallback was previously refused (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}, fallback_command_id={fallback_command_id}): {refusal}"
                    );
                    eprintln!("conn-engine: {detail}");
                    Err(detail)
                }
            };
        }

        let Some(mut message) = message else {
            let detail = format!(
                "steer message does not exist (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command})"
            );
            eprintln!("conn-engine: {detail}");
            return Err(detail);
        };
        // Resolve `app_context` before the final shutdown/ownership gate so shutdown, drop, or
        // ownership takeover while reading app context cannot invoke a retained live session.
        let app_context = self
            .app_context(thread_id.clone())
            .await
            .unwrap_or_default();
        #[cfg(test)]
        {
            let pause = lock(&self.worker_hooks).steer_before_turn_pause.take();
            if let Some((paused, release)) = pause {
                let _ = paused.send(());
                let _ = release.await;
            }
        }
        self.verify_steer_delivery_open().await.map_err(|reason| {
            format!(
                "steer aborted before steer_turn (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}): {reason}"
            )
        })?;
        #[cfg(test)]
        {
            let pause = lock(&self.worker_hooks)
                .steer_before_live_state_pause
                .take();
            if let Some((paused, release)) = pause {
                let _ = paused.send(());
                let _ = release.await;
            }
        }
        let live = self.live_thread(&thread_id);
        let target = live.as_ref().and_then(|live| {
            #[cfg(test)]
            if let Some(entering) = lock(&self.worker_hooks).steer_entering_live_state.take() {
                let _ = entering.send(());
            }
            let state = lock(&live.state);
            let active = state.active.as_ref().filter(|a| a.run_id == run_id)?;
            Some((
                state.provider_thread.clone()?,
                active.provider_turn_id.clone()?,
            ))
        });
        let delivered = match (live, target) {
            (Some(live), Some((provider_thread, provider_turn_id))) => {
                // A newer delivery can arrive after this worker claimed its row.
                // Recheck after resolving app context and the live provider turn.
                if message["activeWake"] == true || message["creationSource"] == "server" {
                    let mut failures = 0;
                    loop {
                        let (tid, rid, mid) =
                            (thread_id.clone(), run_id.clone(), message_id.clone());
                        let original = message.clone();
                        let check = self
                            .db_store(move |store| {
                                let mut tx = store.tx()?;
                                let current =
                                    if crate::orbit_tasks::skip_stale_steer(&tx, &tid, &rid, &mid)?
                                    {
                                        None
                                    } else {
                                        crate::pull_requests::for_delivery(&mut tx, &tid, original)?
                                    };
                                tx.commit(None)?;
                                Ok(current)
                            })
                            .await;
                        match check {
                            Ok(None) => return Ok(()),
                            Ok(Some(current)) => {
                                message = current;
                                break;
                            }
                            Err(crate::engine::DispatchError::StoreBusy(error)) => {
                                failures += 1;
                                if !self.wait_steer_retry(failures).await {
                                    return Err(format!(
                                        "steer aborted during shutdown or ownership loss while checking wake: {error}"
                                    ));
                                }
                            }
                            Err(error) => return Err(error.to_string()),
                        }
                    }
                }
                let (text, injected) = provider_text(&message);
                let input = SteerInput {
                    thread_id: thread_id.as_str().into(),
                    run_id: run_id.as_str().into(),
                    provider_thread,
                    provider_turn_id,
                    message: TurnMessage {
                        created_by: from_json(message["createdBy"].clone())
                            .unwrap_or(conn_contract::OrchestrationV2Actor::User),
                        creation_source: from_json(message["creationSource"].clone())
                            .unwrap_or(conn_contract::OrchestrationV2CreationSource::Web),
                        scheduled_task_id: message["scheduledTaskId"].as_str().map(str::to_owned),
                        sender_thread_id: message["senderThreadId"].as_str().map(str::to_owned),
                        message_id: message_id.as_str().into(),
                        text,
                        injected,
                        attachments: from_json(message["attachments"].clone()).unwrap_or_default(),
                    },
                    model_selection: model_selection
                        .as_ref()
                        .and_then(|s| from_json(s.clone()).ok()),
                    app_context,
                };
                // Atomically verify under the short gate lock after releasing `live.state` that
                // neither `shutdown()` nor `Drop` closed admission while we waited on `live.state`,
                // and run `steer_turn`'s first poll before releasing the lock.
                let outcome = self
                    .steer_commit_gate
                    .admit_and_start_steer_turn(|| live.session.steer_turn(input))
                    .await
                    .map_err(|reason| {
                        format!(
                            "steer aborted before steer_turn (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}): {reason}"
                        )
                    })?;
                match outcome {
                    Ok(()) => true,
                    Err(error) => {
                        eprintln!(
                            "conn-engine: steer_turn failed (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}): {error}"
                        );
                        false
                    }
                }
            }
            _ => false,
        };
        if delivered {
            return Ok(());
        }
        let command = steer_follow_up_command(
            &thread_id,
            &run_id,
            &message_id,
            &fallback_command_id,
            &message,
            model_selection,
        );
        let commit_gate: Arc<dyn crate::guard::CommitGate> =
            Arc::clone(&self.steer_commit_gate) as Arc<dyn crate::guard::CommitGate>;
        let mut dispatch_failures = 0u32;
        loop {
            self.verify_steer_delivery_open().await.map_err(|reason| {
                format!(
                    "steer aborted before fallback dispatch (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}, fallback_command_id={fallback_command_id}): {reason}"
                )
            })?;
            match self
                .dispatch_value_guarded(command.clone(), None, Some(Arc::clone(&commit_gate)))
                .await
            {
                Ok(_) => return Ok(()),
                Err(crate::engine::DispatchError::StoreBusy(e)) => {
                    if !self.can_retry_steer().await {
                        return Err(format!(
                            "steer aborted during shutdown or ownership loss while queuing declined steer (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}, fallback_command_id={fallback_command_id}): {e}"
                        ));
                    }
                    #[cfg(test)]
                    if let Some(busy) = lock(&self.worker_hooks).steer_busy.take() {
                        let _ = busy.send(());
                    }
                    dispatch_failures += 1;
                    eprintln!(
                        "conn-engine: transient store lock queuing declined steer, retrying (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}, fallback_command_id={fallback_command_id}): {e}"
                    );
                    if !self.wait_steer_retry(dispatch_failures).await {
                        return Err(format!(
                            "steer aborted during shutdown or ownership loss after fallback backoff (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}, fallback_command_id={fallback_command_id}): {e}"
                        ));
                    }
                }
                Err(e) => {
                    let detail = format!(
                        "could not queue a declined steer (thread_id={thread_id}, run_id={run_id}, message_id={message_id}, attempt_id={attempt_id}, command_id={origin_command}, fallback_command_id={fallback_command_id}): {e}"
                    );
                    eprintln!("conn-engine: {detail}");
                    return Err(detail);
                }
            }
        }
    }

    /// `forceStopThread`: ends the provider process without waiting for it, then ends the
    /// active run as interrupted. Used when Stop was ignored.
    pub(crate) async fn force_stop(
        self: &Arc<Self>,
        input: Value,
    ) -> Result<Value, crate::EngineError<Value>> {
        let thread_id = input["threadId"].as_str().unwrap_or_default().to_owned();
        let wanted = input["runId"].as_str().map(str::to_owned);
        let tid = thread_id.clone();
        let (run, accepted) = self
            .db(move |store| -> Result<(Option<Value>, bool), String> {
                let tx = store.tx()?;
                let run = crate::commands::active_run(&tx, &tid)?;
                let accepted = run
                    .as_ref()
                    .and_then(|r| r["id"].as_str())
                    .is_some_and(|id| tx.start_accepted(id));
                tx.rollback();
                Ok((run, accepted))
            })
            .await
            .map_err(crate::EngineError::Internal)?;
        let error = |reason: Option<&str>| {
            let mut e =
                json!({"_tag": "OrchestrationV2ForceStopThreadError", "threadId": thread_id});
            if let Some(reason) = reason {
                e["reason"] = json!(reason);
            }
            crate::EngineError::Rejected(e)
        };
        let run_id = run
            .as_ref()
            .and_then(|r| r["id"].as_str())
            .map(str::to_owned);
        if let (Some(wanted), Some(active)) = (&wanted, &run_id)
            && wanted != active
        {
            return Err(error(Some("superseded")));
        }
        // SIGKILLs the thread's own agent scope first, as upstream does, which works even while the
        // kernel throttles it. Also before the provider accepted the turn: a hung ACP open or a
        // throttled Claude boot already runs its CLI in the scope. Shared scopes (Codex) are
        // never killed here.
        conn_provider_support::agent_scope::current()
            .kill(&thread_id)
            .await;
        // Before the provider accepted the turn, upstream dispatches `run.interrupt` with the Force
        // stop reason, which ends the run "before provider start" and abandons the start; then
        // the session is released.
        if let Some(run_id) = &run_id
            && !accepted
            && run.as_ref().is_some_and(|r| {
                matches!(
                    r["status"].as_str(),
                    Some("preparing" | "starting" | "running")
                )
            })
        {
            let command = json!({
                "type": "run.interrupt",
                "commandId": format!("server:force-stop:{run_id}:{}", self.clock.now_millis()),
                "threadId": thread_id,
                "runId": run_id,
                "reason": crate::commands::FORCE_STOP_REASON,
            });
            if let Err(e) = self.dispatch_value(command).await {
                eprintln!("conn-engine: Force stop could not end the run: {e}");
            }
            self.close_thread_sessions(&thread_id).await;
            return Ok(json!({"outcome": "killed", "sharedWithThreadIds": []}));
        }
        if let Some(live) = self.live_thread(&thread_id) {
            live.take_active();
        }
        self.close_thread_sessions(&thread_id).await;
        if let Some(run_id) = run_id {
            // The Stop result says Force stop ended it.
            let (tid, run) = (thread_id.clone(), run.clone().unwrap_or_default());
            if let Err(e) = self
                .write(move |tx| {
                    crate::commands::write_interrupt_result(
                        tx,
                        &tid,
                        &run,
                        Some(crate::commands::FORCE_STOP_REASON),
                        None,
                    )
                })
                .await
            {
                eprintln!("conn-engine: could not record the Force stop: {e}");
            }
            self.end_run(
                &thread_id,
                &run_id,
                "interrupted",
                None,
                None,
                RunEnd::Settled,
            )
            .await;
        }
        Ok(json!({"outcome": "killed", "sharedWithThreadIds": []}))
    }

    pub(crate) async fn respond(self: Arc<Self>, thread_id: String, request: Value) {
        let response = (|| -> Result<RuntimeRequestResponse, String> {
            Ok(RuntimeRequestResponse {
                request_id: from_json(request["requestId"].clone()).map_err(|e| e.to_string())?,
                decision: match &request["decision"] {
                    Value::Null => None,
                    decision => Some(from_json(decision.clone()).map_err(|e| e.to_string())?),
                },
                feedback: request["feedback"].as_str().map(str::to_owned),
                answers: match &request["answers"] {
                    Value::Null => None,
                    answers => Some(from_json(answers.clone()).map_err(|e| e.to_string())?),
                },
            })
        })();
        let delivered = match (self.live_thread(&thread_id), response) {
            (Some(live), Ok(response)) => live
                .session
                .respond_to_runtime_request(response)
                .await
                .is_ok(),
            _ => false,
        };
        if !delivered {
            let request_id = request["requestId"].as_str().unwrap_or_default().to_owned();
            let _ = self
                .write(move |tx| {
                    if let Some(mut row) = tx.entity(&thread_id, "runtimeRequests", &request_id)? {
                        row["status"] = json!("expired");
                        tx.append(Draft::new(&thread_id, "runtime-request.updated", row))?;
                        let effects =
                            crate::families::on_child_request(tx, &thread_id, &request_id)?;
                        tx.enqueue(None, &effects)?;
                    }
                    Ok(())
                })
                .await;
        }
    }

    /// Tells the observer a run ended, when it started (an attempt exists) and is now final.
    pub(crate) async fn observe_end(
        &self,
        observer: Arc<dyn crate::TurnObserver>,
        thread_id: String,
        run_id: String,
    ) {
        let (tid, rid) = (thread_id.clone(), run_id.clone());
        let read = self
            .db(
                move |store| -> Result<Option<(Value, Option<String>)>, String> {
                    let tx = store.tx()?;
                    let found = (|| {
                        let Some(run) = tx.entity(&tid, "runs", &rid)? else {
                            return Ok(None);
                        };
                        let thread = tx.thread(&tid)?;
                        let root_of = |pid: &str| -> Result<Option<String>, String> {
                            Ok(tx
                                .project(pid)?
                                .and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned)))
                        };
                        // A bound folder is no managed checkout: nothing refreshes it, and no
                        // project row is read for it.
                        let cwd = match &thread {
                            Some(t) => match crate::directory::resolve_with(t, root_of)? {
                                Ok(crate::directory::ThreadDirectory::Folder(_)) | Err(_) => None,
                                Ok(directory) => directory.cwd().map(str::to_owned),
                            },
                            None => None,
                        };
                        Ok(Some((run, cwd)))
                    })();
                    tx.rollback();
                    found
                },
            )
            .await;
        let Ok(Some((run, cwd))) = read else { return };
        if run["activeAttemptId"].is_null() || crate::commands::is_live(&run) {
            return;
        }
        let point = crate::TurnPoint {
            thread_id,
            run_id,
            run_ordinal: run["ordinal"].as_u64().unwrap_or(1),
            root_node_id: run["rootNodeId"].as_str().unwrap_or_default().to_owned(),
            cwd,
        };
        let status = run["status"].as_str().unwrap_or("failed").to_owned();
        tokio::spawn(async move { observer.turn_ended(point, status).await });
    }

    /// Closes provider sessions idle for `idle`, so an idle thread does not keep a provider
    /// process. The next turn opens a session and resumes the stored provider thread.
    pub(crate) async fn reap_idle(self: &Arc<Self>, idle: crate::IdleTimeout) {
        let idle_threads: Vec<_> = lock(&self.live)
            .iter()
            .filter(|(_, live)| live.idle_for(self.clock.now_millis(), idle, self.idle_max_hold))
            .map(|(id, live)| (id.clone(), Arc::downgrade(live)))
            .collect();
        for (thread_id, observed) in idle_threads {
            if let Some(host) = &self.host
                && host.has_listening_agent_server(&thread_id).await
            {
                continue;
            }
            let live = {
                let mut sessions = lock(&self.live);
                if sessions.get(&thread_id).is_some_and(|live| {
                    observed.ptr_eq(&Arc::downgrade(live))
                        && live.idle_for(self.clock.now_millis(), idle, self.idle_max_hold)
                }) {
                    sessions.remove(&thread_id)
                } else {
                    None
                }
            };
            if let Some(live) = live {
                self.command_output.finish_thread(&thread_id);
                self.live_preview.retire_thread(&thread_id);
                self.release(&thread_id, live, self.now_ms()).await;
            }
        }
        let idle_detached_candidates: Vec<_> = lock(&self.detached)
            .iter()
            .filter(|(_, live)| live.idle_for(self.clock.now_millis(), idle, self.idle_max_hold))
            .map(|(id, live)| (id.clone(), Arc::downgrade(live)))
            .collect();
        for (thread_id, observed) in idle_detached_candidates {
            if let Some(host) = &self.host
                && host.has_listening_agent_server(&thread_id).await
            {
                continue;
            }
            let live = {
                let mut detached = lock(&self.detached);
                detached
                    .iter()
                    .position(|(id, live)| {
                        id == &thread_id
                            && observed.ptr_eq(&Arc::downgrade(live))
                            && live.idle_for(self.clock.now_millis(), idle, self.idle_max_hold)
                    })
                    .map(|pos| detached.remove(pos).1)
            };
            if let Some(live) = live {
                let released_at = self.now_ms();
                self.release(&thread_id, live, released_at).await;
            }
        }
    }

    fn revoke_tools(&self, key: Option<&str>) {
        if let (Some(host), Some(key)) = (&self.host, key) {
            host.session_closed(key);
        }
    }

    /// Tools a session that did not open got: a reused credential goes back to the kept
    /// ones (upstream revokes only a credential it issued for the failed open); a new one is revoked.
    fn unused_tools(
        &self,
        thread_id: &str,
        instance: &str,
        tools: Option<crate::AgentTools>,
        reused: bool,
    ) {
        match tools {
            Some(tools) if reused && !self.shutting_down() => {
                self.keep_tools(thread_id, instance, tools);
            }
            tools => self.revoke_tools(tools.as_ref().map(|t| t.key.as_str())),
        }
    }

    /// Keeps a closed session's tools for the thread's next session while the shared
    /// process that holds them runs.
    fn keep_tools(&self, thread_id: &str, instance: &str, tools: crate::AgentTools) {
        let kept = KeptTools {
            instance: instance.to_owned(),
            tools,
        };
        let (replaced, evicted) = {
            let mut map = lock(&self.kept_tools);
            let replaced = map.insert(thread_id.to_owned(), kept);
            let evicted = if map.len() > MAX_KEPT_TOOLS {
                let other = map.keys().find(|k| k.as_str() != thread_id).cloned();
                other.and_then(|k| map.remove(&k))
            } else {
                None
            };
            (replaced, evicted)
        };
        for old in replaced.into_iter().chain(evicted) {
            self.revoke_tools(Some(&old.tools.key));
        }
    }

    /// Revokes the kept tools that `matches` (thread, instance) selects.
    pub(crate) fn drop_kept_tools(&self, matches: impl Fn(&str, &str) -> bool) {
        let dropped: Vec<KeptTools> = {
            let mut map = lock(&self.kept_tools);
            let keys: Vec<String> = map
                .iter()
                .filter(|(thread, kept)| matches(thread, &kept.instance))
                .map(|(thread, _)| thread.clone())
                .collect();
            keys.iter().filter_map(|k| map.remove(k)).collect()
        };
        for kept in dropped {
            self.revoke_tools(Some(&kept.tools.key));
        }
    }

    /// Closes every provider session, side by side, ending its process and what the process
    /// started. The server calls this before it exits. No session opens after it began.
    pub(crate) async fn close_all_sessions(self: &Arc<Self>) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let mut closing: Vec<(String, Arc<LiveThread>)> = lock(&self.live).drain().collect();
        closing.append(&mut lock(&self.detached));
        let mut closes = Vec::with_capacity(closing.len());
        self.drop_kept_tools(|_, _| true);
        for (thread_id, live) in closing {
            self.command_output.finish_thread(&thread_id);
            self.live_preview.retire_thread(&thread_id);
            self.revoke_tools(live.tools.as_ref().map(|t| t.key.as_str()));
            let inner = Arc::clone(self);
            closes.push(tokio::spawn(async move {
                live.session.close().await;
                live.closed.notify_one();
                // What was said in a call is stored before the store closes.
                if lock(&live.state).had_voice_call {
                    let stored = inner.stored(&live);
                    let _ = tokio::time::timeout(inner.launch_grace, stored).await;
                }
            }));
        }
        for close in closes {
            let _ = close.await;
        }
    }

    fn shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Ends the thread's provider session; a workspace handoff closes it this way too. As in
    /// Upstream (`releaseEntry` in `ProviderSessionManager.ts`), the agent tools it got are revoked
    /// once its process has ended, with those kept for other threads on that process. While a
    /// shared process (Codex's `app-server`) still runs, its MCP client may still use them,
    /// so they are kept for the thread's next session.
    pub(crate) async fn close_session(self: &Arc<Self>, thread_id: &str) {
        let live = lock(&self.live).remove(thread_id);
        if let Some(live) = live {
            let released_at = self.now_ms();
            self.command_output.finish_thread(thread_id);
            self.live_preview.retire_thread(thread_id);
            self.release(thread_id, live, released_at).await;
        }
    }

    /// Force stop, deletion and settlement: the thread's session and every one a fresh run
    /// moved aside.
    pub(crate) async fn close_thread_sessions(self: &Arc<Self>, thread_id: &str) {
        self.close_session(thread_id).await;
        let detached: Vec<(String, Arc<LiveThread>)> = lock(&self.detached)
            .extract_if(.., |(id, _)| id == thread_id)
            .collect();
        for (thread_id, live) in detached {
            let released_at = self.now_ms();
            self.release(&thread_id, live, released_at).await;
        }
    }

    /// Closes one session: its tools, its row, the native subagents of a process that ended
    /// with it and, where they end with it, its rosters.
    async fn release(&self, thread_id: &str, live: Arc<LiveThread>, released_at: i64) {
        // The pump stores what the session sent in order. A turn the close itself ends
        // says so (`TerminalCause::SessionClosed`), so it detaches the run instead of
        // ending it as a Stop; a Stop the provider confirmed before keeps its status.
        let closed = live.session.close().await;
        // Before the tools are kept: the thread's next session may get the same ones.
        self.session_ended(&live);
        let instance = self
            .providers
            .resolve(&live.instance)
            .map(|p| p.instance_id().as_str().to_owned())
            .unwrap_or_else(|| live.instance.clone());
        match (closed, live.tools.clone()) {
            (conn_provider::Closed::RuntimeShared, Some(tools)) if !self.shutting_down() => {
                self.keep_tools(thread_id, &instance, tools);
            }
            (closed, tools) => {
                self.revoke_tools(tools.as_ref().map(|t| t.key.as_str()));
                if closed == conn_provider::Closed::RuntimeStopped {
                    self.drop_kept_tools(|_, kept| kept == instance);
                }
            }
        }
        // Only a process that ended takes its native subagents along; a shared one
        // (Codex's `app-server`) may still run them.
        if live.background_tasks_end_with_process
            && closed == conn_provider::Closed::RuntimeStopped
            && !self.shutting_down()
        {
            self.end_released_subagents(thread_id, &live.provider_session_id, released_at)
                .await;
        }
        // The pump stores what the session sent before the close returned, then detaches a
        // run it left open. A process that outlives the session (Codex's shared
        // `app-server`) still reports the subagents it runs for it, as upstream's adapter keeps
        // their turn contexts: the pump then reads on until the session drops its events.
        // `notify_one` keeps a permit, so a pump not yet waiting still sees it.
        *lock(&live.release) = Some(if self.shutting_down() {
            conn_provider::Closed::RuntimeStopped
        } else {
            closed
        });
        live.closed.notify_one();
        if !self.shutting_down() {
            self.record_release(thread_id, &live.provider_session_id)
                .await;
            self.session_released();
        }
        if live.background_tasks_end_with_process && !self.shutting_down() {
            self.clear_released_rosters(thread_id, &live.provider_session_id)
                .await;
        }
    }

    /// A run its session left open fails: the session ended during the turn.
    async fn end_detached_run(self: &Arc<Self>, thread_id: &str, live: &LiveThread) {
        if let Some(active) = live.take_active() {
            // Upstream's adapters end a turn whose CLI died with a failed `turn.terminal`, which the
            // ingestor marks as out of memory when the scope was OOM-killed.
            let failure = oom_failure(thread_id, "failed", Some(session_ended())).await;
            self.end_run(
                thread_id,
                &active.run_id,
                "failed",
                failure.map(Into::into),
                None,
                RunEnd::Detached,
            )
            .await;
        }
    }

    /// `writeReleasedSessionEvents` and `writeReleasedRuntimeRequestEvents` in upstream's
    /// `ProviderSessionManager.ts`: the session's row says `stopped`, and the requests it
    /// alone could answer (`responseCapability.type: live`) are `expired`.
    async fn record_release(&self, thread_id: &str, provider_session_id: &str) {
        let (tid, sid) = (thread_id.to_owned(), provider_session_id.to_owned());
        let written = self
            .write(move |tx| {
                let now = tx.now().to_owned();
                if let Some(mut session) = tx.entity(&tid, "providerSessions", &sid)?
                    && !matches!(session["status"].as_str(), Some("stopped" | "error"))
                {
                    session["status"] = json!("stopped");
                    if session.get("extensionStatuses").is_some() {
                        session["extensionStatuses"] = json!([]);
                    }
                    session["updatedAt"] = json!(now);
                    session["lastError"] = Value::Null;
                    tx.append(
                        Draft::new(&tid, "provider-session.updated", session).payload_instance(),
                    )?;
                }
                let mut effects = vec![];
                for mut request in tx.entities(&tid, "runtimeRequests")? {
                    let live = request["responseCapability"]["type"] == "live"
                        && request["responseCapability"]["providerSessionId"] == sid.as_str();
                    if request["status"] == "pending" && live {
                        request["status"] = json!("expired");
                        let id = request["id"].as_str().unwrap_or_default().to_owned();
                        tx.append(Draft::new(&tid, "runtime-request.updated", request))?;
                        effects.extend(crate::families::on_child_request(tx, &tid, &id)?);
                    }
                }
                tx.enqueue(None, &effects)?;
                Ok(())
            })
            .await;
        if let Err(e) = written {
            eprintln!("conn-engine: could not record a released session: {e}");
        }
    }

    /// `readReleasedProviderThreads`: the session's background tasks ended with its process,
    /// so its provider threads' rosters (`pendingBackgroundTasks`) are cleared.
    fn now_ms(&self) -> i64 {
        i64::try_from(self.clock.now_millis()).unwrap_or(i64::MAX)
    }

    /// `writeReleasedSubagentEvents`: the released session's open native subagents end
    /// interrupted.
    async fn end_released_subagents(&self, thread_id: &str, provider_session_id: &str, at: i64) {
        let (tid, sid) = (thread_id.to_owned(), provider_session_id.to_owned());
        let result = self
            .write(move |tx| {
                crate::families::end_orphaned_native_subagents(
                    tx,
                    &tid,
                    "interrupted",
                    Some(&crate::families::ReleasedSession {
                        provider_session_id: &sid,
                        released_at: at,
                    }),
                )
            })
            .await;
        if let Err(e) = result {
            eprintln!("conn-engine: could not end orphaned subagents: {e}");
        }
    }

    async fn clear_released_rosters(&self, thread_id: &str, provider_session_id: &str) {
        let (tid, sid) = (thread_id.to_owned(), provider_session_id.to_owned());
        let cleared = self
            .write(move |tx| {
                for mut thread in tx.entities(&tid, "providerThreads")? {
                    let held = thread["pendingBackgroundTasks"]
                        .as_array()
                        .is_some_and(|tasks| !tasks.is_empty());
                    if thread["providerSessionId"] == sid.as_str() && held {
                        thread["pendingBackgroundTasks"] = json!([]);
                        tx.append(
                            Draft::new(&tid, "provider-thread.updated", thread).payload_instance(),
                        )?;
                    }
                }
                Ok(())
            })
            .await;
        if let Err(e) = cleared {
            eprintln!("conn-engine: could not clear released background tasks: {e}");
        }
    }
}

/// What the pump's wait ended with.
#[expect(
    clippy::large_enum_variant,
    reason = "one short-lived value per pump step; boxing would allocate for every event"
)]
enum Next {
    /// An event, or `None` once the session's events ended.
    Event(Option<ProviderEvent>),
    /// The session closed: what was received is still stored.
    Closed,
    /// A waiter wants the events already sent stored; this many are waiting.
    Stored(u64),
    /// A held snapshot came due at this time.
    Flush(u64),
    /// After a close on a shared process: every event the session sent before it is stored.
    Drained,
}

/// Upstream's `ProviderEventIngestor`: a failed turn whose agent scope the kernel killed for memory
/// says so.
async fn oom_failure(thread_id: &str, status: &str, failure: Option<Value>) -> Option<Value> {
    if status != "failed" {
        return failure;
    }
    if !conn_provider_support::agent_scope::current()
        .oom_killed(thread_id)
        .await
    {
        return failure;
    }
    Some(out_of_memory(failure))
}

/// `{ ...failure, message: "Killed: out of memory.", code: "oom_kill" }`.
fn out_of_memory(failure: Option<Value>) -> Value {
    let mut reported = failure.unwrap_or_else(|| json!({"class": "provider_error"}));
    reported["message"] = json!("Killed: out of memory.");
    reported["code"] = json!("oom_kill");
    reported
}

#[cfg(test)]
#[test]
fn an_oom_killed_turn_keeps_its_class_and_says_out_of_memory() {
    assert_eq!(
        out_of_memory(Some(session_ended())),
        json!({"class": "provider_error", "message": "Killed: out of memory.", "code": "oom_kill", "retryable": null})
    );
    assert_eq!(
        out_of_memory(Some(json!({"class": "x", "message": "m", "detail": "d"}))),
        json!({"class": "x", "message": "Killed: out of memory.", "code": "oom_kill", "detail": "d"})
    );
}

fn session_ended() -> Value {
    failure(
        "provider_error",
        "The provider session ended during the turn.",
        None,
    )
}

/// Rebind unread steers in the run-end transaction. A late provider rejection and
/// this recovery share one receipt per attempt.
fn requeue_unread_steers(
    tx: &mut crate::store::Tx<'_>,
    thread_id: &str,
    run_id: &str,
    unread_steers: &[(u64, String)],
    status: &str,
) -> crate::store::StoreResult<Vec<crate::commands::Effect>> {
    let mut effects = vec![];
    for (_, message_id) in unread_steers {
        let Some(message) = tx.entity(thread_id, "messages", message_id)? else {
            continue;
        };
        // The watcher has advanced and Orbit already recorded delivery. Neither will
        // resend an unread wake. Keep the existing failure policy for other steers.
        if status == "failed" && message["activeWake"] != true {
            continue;
        }
        effects.extend(requeue_steer(
            tx,
            thread_id,
            run_id,
            message_id,
            &message,
            crate::commands::message_dispatch,
        )?);
    }
    Ok(effects)
}

/// Normal turn completion and startup recovery share the same attempt receipt.
pub(crate) fn requeue_steer(
    tx: &mut crate::store::Tx<'_>,
    thread_id: &str,
    run_id: &str,
    message_id: &str,
    message: &Value,
    dispatch: crate::commands::Handler,
) -> crate::store::StoreResult<Vec<crate::commands::Effect>> {
    let (attempt_id, model_selection) =
        crate::store::Store::latest_steer_attempt(tx.sql(), thread_id, run_id, message_id)?;
    let fallback_command_id = steer_fallback_command_id(run_id, message_id, attempt_id.as_deref());
    if tx.outcome(&fallback_command_id)?.is_some() {
        return Ok(vec![]);
    }
    let command = steer_follow_up_command(
        thread_id,
        run_id,
        message_id,
        &fallback_command_id,
        message,
        model_selection,
    );
    let key = crate::store::ReceiptKey {
        command_id: &fallback_command_id,
        command_type: "message.dispatch",
        owner: crate::store::ReceiptOwner::Thread(thread_id),
    };
    match dispatch(tx, command) {
        Ok(follow_effects) => {
            tx.record_accepted_receipt(&key)?;
            return Ok(follow_effects);
        }
        Err(
            crate::commands::CommandError::Rejected(reason)
            | crate::commands::CommandError::ThreadArchived(reason),
        ) => {
            tx.record_refusal(&key, &reason)?;
            eprintln!(
                "conn-engine: could not queue unread steer (thread_id={thread_id}, run_id={run_id}, message_id={message_id}): {reason}"
            );
        }
        Err(crate::commands::CommandError::SelectionRefused(refusal)) => {
            eprintln!(
                "conn-engine: could not queue unread steer (thread_id={thread_id}, run_id={run_id}, message_id={message_id}): {}",
                refusal.message
            );
        }
        Err(crate::commands::CommandError::InVoiceCall(reason)) => {
            eprintln!(
                "conn-engine: could not queue unread steer (thread_id={thread_id}, run_id={run_id}, message_id={message_id}): {reason}"
            );
        }
        Err(crate::commands::CommandError::Store(e)) => return Err(e),
    }
    Ok(vec![])
}

fn is_steer_item(item: &Value) -> bool {
    matches!(item["type"].as_str(), Some("user_message" | "notification"))
        && matches!(
            item["inputIntent"].as_str(),
            Some("steer" | "promoted_queued_to_steer")
        )
}

/// Shared fallback command id for a steer attempt so `end_run`, `steer_declined`, and
/// `Inner::steer` deduplicate on one receipt instead of creating duplicate follow-up runs.
fn steer_fallback_command_id(run_id: &str, message_id: &str, attempt_id: Option<&str>) -> String {
    match attempt_id.filter(|id| !id.is_empty()) {
        Some(attempt_id) => format!("command:steer-follow-up-attempt:{attempt_id}"),
        None => format!("command:steer-declined:{run_id}:{message_id}"),
    }
}

/// The `message.dispatch` that queues a declined steer after the run it targeted.
fn steer_follow_up_command(
    thread_id: &str,
    run_id: &str,
    message_id: &str,
    fallback_command_id: &str,
    message: &Value,
    model_selection: Option<Value>,
) -> Value {
    let mut command = json!({
        "type": "message.dispatch",
        "commandId": fallback_command_id,
        "threadId": thread_id,
        "messageId": message_id,
        "text": message["text"],
        "attachments": message["attachments"],
        "dispatchMode": {"type": "queue_after_active"},
        "steerFollowUpOfRunId": run_id,
        "activeWake": message["activeWake"] == true,
        "createdBy": message["createdBy"],
        "creationSource": message["creationSource"],
    });
    if let Some(selection) = model_selection {
        command["modelSelection"] = selection;
    }
    // The same message id overwrites the stored message: keep who sent it and why
    // (`EffectWorker.ts:385`).
    for field in [
        "context",
        "notification",
        "providerContinuation",
        "delegatedCompletion",
        "scheduledTaskId",
        "senderThreadId",
        "linkedSender",
        // An annotation run stays one (`commands::annotations`).
        "annotationRun",
    ] {
        if message[field].is_object() || message[field].is_string() {
            command[field] = message[field].clone();
        }
    }
    command
}

pub(crate) struct RunFailure {
    pub(crate) detail: Value,
    pub(crate) retry: Option<TerminalRetry>,
}

impl From<Value> for RunFailure {
    fn from(detail: Value) -> Self {
        Self {
            detail,
            retry: None,
        }
    }
}

/// Only a provider terminal that carries a retry can replace a live retry row.
pub(crate) struct TerminalRetry {
    pub(crate) provider_thread_id: conn_contract::ProviderThreadId,
    pub(crate) provider_turn_id: ProviderTurnId,
    pub(crate) retry: conn_contract::ProviderRetry,
}

enum Translated {
    Ignore,
    Event(Draft),
    ProviderTurn(ProviderTurnId, Draft),
    /// The run's turn ended.
    Terminal {
        status: &'static str,
        failure: Option<Value>,
        retry: Option<TerminalRetry>,
        /// The native thread cannot take another turn.
        broken: bool,
        /// The provider's stop reason.
        reason: Option<String>,
        /// `Detached` when the run's native children keep working without it.
        end: RunEnd,
    },
    /// A provider-made thread (a subagent's child): created once, never overwritten.
    CreateThread(Value, bool),
    /// A steer was taken or dropped: the user message's turn item follows.
    Steer {
        message_id: String,
        status: &'static str,
        at_prompt_start: bool,
    },
    /// A steer the provider took was refused or failed later: queue it after the run.
    SteerDeclined {
        run_id: String,
        message_id: String,
    },
    /// The provider has output with no turn running and asks for one.
    Continuation(Box<conn_provider::ContinuationRequest>),
    VoiceTurnTaken(String),
    /// `subagent.updated`, then the child thread follows the subagent's model.
    Subagent(Draft, Value),
}

/// The instance and model of `run`, when neither the thread nor the Hub gave a context size
/// (`window`) and the run chose none, and it names a model.
fn unsized_model(run: &Value, window: Option<u64>) -> Option<(String, String)> {
    let selection = crate::commands::normalize_model_selection(&run["modelSelection"]);
    let chose = selection["options"]
        .as_array()
        .is_some_and(|options| options.iter().any(|o| o["id"] == "contextWindow"));
    let model = selection["model"].as_str()?;
    (window.is_none() && !chose && !crate::commands::names_no_model(&selection)).then_some((
        run["providerInstanceId"].as_str()?.to_owned(),
        model.to_owned(),
    ))
}

/// The context size an event of `thread_id`'s own turn or provider thread reports.
fn reported_window(translated: &Translated, thread_id: &str) -> Option<u64> {
    let draft = match translated {
        Translated::ProviderTurn(_, draft) | Translated::Event(draft) => draft,
        _ => return None,
    };
    let usage = match draft.event_type {
        "provider-turn.updated" => "tokenUsage",
        "provider-thread.updated" => "contextUsage",
        _ => return None,
    };
    let tokens = draft.payload[usage]["maxTokens"].as_u64();
    tokens.filter(|tokens| *tokens > 0 && draft.thread_id == thread_id)
}

/// `providerThreadLoadKey`: the native thread, the provider's load part of the selection,
/// and the runtime policy.
fn thread_load_key(
    session: &dyn Session,
    thread: &ProviderThread,
    selection: &conn_contract::ModelSelection,
    policy: &RuntimePolicy,
) -> String {
    let native = thread.native_thread_ref.as_ref().map_or_else(
        || to_json(&thread.id),
        |native| {
            let native = to_json(native);
            json!(format!(
                "{}:{}",
                native["driver"].as_str().unwrap_or_default(),
                native["nativeId"].as_str().unwrap_or_default()
            ))
        },
    );
    json!({
        "providerThread": native,
        "modelSelection": to_json(&session.thread_load_model_selection(selection)),
        "runtimePolicy": to_json(policy),
    })
    .to_string()
}

fn is_grok_command_correction(
    previous: &Value,
    item: &Value,
    evidence: conn_provider::NativeCommandEvidence,
    open: bool,
) -> bool {
    use conn_provider::NativeCommandOutput;
    if item["type"] != "command_execution"
        || previous["monitor"] == true
        || item["monitor"] == true
        || item["nativeItemRef"]["driver"] != "grok"
        || item["nativeItemRef"]["nativeId"]
            .as_str()
            .is_none_or(str::is_empty)
        || previous["nativeItemRef"] != item["nativeItemRef"]
        || item["providerTurnId"].as_str().is_none_or(str::is_empty)
        || previous["providerTurnId"] != item["providerTurnId"]
    {
        return false;
    }
    let prior_status = previous["status"].as_str();
    let status = item["status"].as_str();
    let prior_exit = previous["exitCode"].as_i64();
    let new_exit = evidence.exit_code;
    if !matches!(status, Some("completed" | "failed"))
        || (!open && !matches!(prior_status, Some("completed" | "failed")))
        || (prior_status == Some("failed") && status != prior_status)
        || new_exit.is_some_and(|code| (code == 0) != (status == Some("completed")))
        || new_exit
            .zip(prior_exit)
            .is_some_and(|(new, old)| new != old)
        || (!open && new_exit.is_none() && status != prior_status)
    {
        return false;
    }
    let old = previous["output"].as_str().unwrap_or_default();
    let new = item["output"].as_str().unwrap_or_default();
    let richer = !new.is_empty()
        && match evidence.output {
            NativeCommandOutput::Absent => false,
            NativeCommandOutput::Initial => new != old && !old.starts_with(new),
            NativeCommandOutput::Extended => new.len() > old.len() && new.starts_with(old),
        };
    (open && (evidence.output != NativeCommandOutput::Absent || new_exit.is_some()))
        || (new_exit.is_some() && prior_exit.is_none())
        || richer
}

/// Maps one provider event to a domain event. Adding an event kind is one arm here.
fn translate(thread_id: &str, active: Option<&ActiveRun>, event: ProviderEvent) -> Translated {
    let run_id = active.map(|a| a.run_id.as_str());
    let root = active.map(|a| a.root_node_id.as_str());
    // Provider rows name their thread and run; fill them in when a provider leaves them out.
    // A row of another thread (a subagent's child thread) goes to that thread, without the
    // parent's run.
    let scoped = |event_type: &'static str, mut payload: Value| {
        let node = payload["nodeId"].as_str().map(str::to_owned);
        if let Some(child) = payload["threadId"].as_str().filter(|t| *t != thread_id) {
            let child = child.to_owned();
            let run = payload["runId"].as_str().map(str::to_owned);
            return Draft::new(&child, event_type, payload)
                .run(run.as_deref())
                .node(node.as_deref());
        }
        if payload.is_object() {
            if payload["threadId"].is_null() {
                payload["threadId"] = json!(thread_id);
            }
            if payload.get("runId").is_none_or(Value::is_null) && run_id.is_some() {
                payload["runId"] = json!(run_id);
            }
        }
        Draft::new(thread_id, event_type, payload)
            .run(run_id)
            .node(node.as_deref().or(root))
    };
    match event {
        ProviderEvent::ProviderSessionUpdated { provider_session } => {
            Translated::Event(Draft::new(
                thread_id,
                "provider-session.updated",
                to_json(&provider_session),
            ))
        }
        // Upstream's `ProviderEventIngestor`: a provider thread goes to its app thread (a subagent's
        // child thread has its own).
        ProviderEvent::ProviderThreadUpdated { provider_thread } => {
            let payload = to_json(&provider_thread);
            let target = payload["appThreadId"]
                .as_str()
                .unwrap_or(thread_id)
                .to_owned();
            Translated::Event(Draft::new(&target, "provider-thread.updated", payload))
        }
        // A provider turn of another thread (a subagent's turn on its child thread) goes to
        // that thread, under its own node, outside the run.
        ProviderEvent::ProviderTurnUpdated {
            thread_id: Some(other),
            provider_turn,
        } if other.as_str() != thread_id => {
            let payload = to_json(&provider_turn);
            let node = payload["nodeId"].as_str().map(str::to_owned);
            Translated::Event(
                Draft::new(other.as_str(), "provider-turn.updated", payload).node(node.as_deref()),
            )
        }
        ProviderEvent::ProviderTurnUpdated { provider_turn, .. } => {
            let payload = to_json(&provider_turn);
            let id = from_json(payload["id"].clone());
            let draft = Draft::new(thread_id, "provider-turn.updated", payload)
                .run(run_id)
                .node(root);
            match id {
                Ok(id) => Translated::ProviderTurn(id, draft),
                Err(_) => Translated::Event(draft),
            }
        }
        // A child's lifecycle can outlast its spawning turn. Its row identifies the
        // owning run and node even while another run consumes the event stream.
        ProviderEvent::NodeUpdated { node } => Translated::Event(
            Draft::new(&node.thread_id, "node.updated", to_json(&node))
                .run(node.run_id.as_deref().or(run_id))
                .node(Some(&node.id)),
        ),
        ProviderEvent::SubagentUpdated { subagent } => {
            let payload = to_json(&subagent);
            let draft = Draft::new(&subagent.thread_id, "subagent.updated", payload.clone())
                .run(subagent.run_id.as_deref().or(run_id))
                .node(Some(&subagent.id));
            Translated::Subagent(draft, payload)
        }
        ProviderEvent::MessageUpdated { message } => {
            Translated::Event(scoped("message.updated", to_json(&message)))
        }
        ProviderEvent::TurnItemUpdated { turn_item }
        | ProviderEvent::NativeCommandExit { turn_item, .. }
        | ProviderEvent::McpAppCapture { turn_item, .. } => {
            Translated::Event(scoped("turn-item.updated", to_json(&turn_item)))
        }
        ProviderEvent::RuntimeRequestUpdated {
            thread_id: Some(other),
            runtime_request,
        } if other.as_str() != thread_id => {
            let payload = to_json(&runtime_request);
            let node = payload["nodeId"].as_str().map(str::to_owned);
            Translated::Event(
                Draft::new(other.as_str(), "runtime-request.updated", payload)
                    .node(node.as_deref()),
            )
        }
        ProviderEvent::RuntimeRequestUpdated {
            runtime_request, ..
        } => Translated::Event(
            Draft::new(
                thread_id,
                "runtime-request.updated",
                to_json(&runtime_request),
            )
            .run(run_id)
            .node(root),
        ),
        ProviderEvent::PlanUpdated { plan } => {
            Translated::Event(scoped("plan.updated", to_json(&plan)))
        }
        // The pump sends live command output to the hub, and stores speech, before it translates.
        ProviderEvent::CommandOutputDelta { .. }
        | ProviderEvent::BackgroundTaskProgress
        | ProviderEvent::Speech { .. } => Translated::Ignore,
        // An earlier run's terminal that comes late (an abandoned start's) ends that turn only:
        // Upstream routes a terminal to the run whose turn it ends, never to the next one.
        ProviderEvent::TurnTerminal(terminal)
            if active.is_some_and(|a| a.ordinal != u64::from(terminal.run_ordinal)) =>
        {
            Translated::Ignore
        }
        ProviderEvent::TurnTerminal(terminal) => {
            let status = status_name(terminal.status);
            let failure = match (&terminal.status, terminal.failure) {
                (TurnStatus::Failed, Some(f)) => Some(to_json(&f)),
                (TurnStatus::Failed, None) => {
                    Some(failure("provider_error", "The provider turn failed.", None))
                }
                _ => None,
            };
            let broken = terminal.thread_disposition == ThreadDisposition::Broken;
            // The session's close ended the turn: the run detaches, as when its session ends
            // during the turn. Only the provider's own end confirms a Stop.
            if terminal.cause == conn_provider::TerminalCause::SessionClosed
                && terminal.status != TurnStatus::Completed
            {
                return Translated::Terminal {
                    status: "failed",
                    failure: Some(session_ended()),
                    retry: None,
                    broken,
                    reason: None,
                    end: RunEnd::Detached,
                };
            }
            Translated::Terminal {
                status,
                failure,
                retry: terminal.retry.map(|retry| TerminalRetry {
                    provider_thread_id: terminal.provider_thread_id,
                    provider_turn_id: terminal.provider_turn_id,
                    retry,
                }),
                broken,
                reason: terminal.reason,
                // A failed root whose native children keep working settles without them
                // (`childTurnsContinue`).
                end: if terminal.status == TurnStatus::Failed && terminal.child_turns_continue {
                    RunEnd::Detached
                } else {
                    RunEnd::Settled
                },
            }
        }
        ProviderEvent::AppThreadCreated {
            app_thread,
            create_only,
        } => Translated::CreateThread(to_json(&app_thread), create_only.unwrap_or(false)),
        ProviderEvent::SteerUpdated {
            message_id,
            status,
            at_prompt_start,
            ..
        } => Translated::Steer {
            message_id: message_id.as_str().to_owned(),
            status: match status {
                SteerStatus::Pending => "pending",
                SteerStatus::Completed => "completed",
                SteerStatus::Cancelled => "cancelled",
            },
            at_prompt_start: at_prompt_start.unwrap_or(false),
        },
        ProviderEvent::SteerDeclined {
            run_id, message_id, ..
        } => Translated::SteerDeclined {
            run_id: run_id.as_str().to_owned(),
            message_id: message_id.as_str().to_owned(),
        },
        ProviderEvent::ContinuationRequested(request) => {
            Translated::Continuation(Box::new(request))
        }
        ProviderEvent::VoiceTurnTaken { voice_turn, .. } => Translated::VoiceTurnTaken(voice_turn),
        // Handled before translation.
        ProviderEvent::BackgroundWorkUpdated { .. } | ProviderEvent::ContinuationUpdated { .. } => {
            Translated::Ignore
        }
    }
}

/// The native thread id of a provider thread row.
fn native_thread_id(provider_thread: &Value) -> Option<String> {
    provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned)
}

/// Outcome of a fail-closed store-ownership check for steer delivery.
enum SteerOwnership {
    Owned,
    Busy(String),
    Lost(String),
}

struct SteerGateState {
    closed: bool,
    in_flight: usize,
}

/// Admission and drain gate for steer delivery and fallback commits:
/// - `state` is a tiny leaf mutex held only to inspect/update `{ closed, in_flight }` (never held
///   across SQLite I/O or any `.await`).
/// - `close_for_shutdown()` publishes `closed = true` and `shutdown_entered = true` synchronously
///   on the very first poll of `shutdown()`, refusing any subsequent `commit_if_open` or
///   `admit_steer_turn`, while `wait_drained().await` asynchronously waits for any already-admitted
///   in-flight commit without blocking the Tokio executor thread.
/// - `execution` serializes the synchronous commit callback against `close_for_drop()`. Drop
///   closes admission, interrupts any running SQLite statement, then joins this critical section.
///   Interrupt alone cannot fence a COMMIT that has not started yet. The callback runs on the
///   blocking store worker and must not await the Tokio executor or acquire provider state.
pub(crate) struct SteerFallbackCommitGate {
    state: std::sync::Mutex<SteerGateState>,
    execution: std::sync::Mutex<()>,
    drained: tokio::sync::Notify,
    shutdown_entered: Arc<std::sync::atomic::AtomicBool>,
    engine_dropped: Arc<std::sync::atomic::AtomicBool>,
    interrupt_handle: rusqlite::InterruptHandle,
    #[cfg(test)]
    pub(crate) in_commit_pause:
        std::sync::Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
}

impl SteerFallbackCommitGate {
    pub(crate) fn new(
        shutdown_entered: Arc<std::sync::atomic::AtomicBool>,
        engine_dropped: Arc<std::sync::atomic::AtomicBool>,
        interrupt_handle: rusqlite::InterruptHandle,
    ) -> Self {
        Self {
            state: std::sync::Mutex::new(SteerGateState {
                closed: false,
                in_flight: 0,
            }),
            execution: std::sync::Mutex::new(()),
            drained: tokio::sync::Notify::new(),
            shutdown_entered,
            engine_dropped,
            interrupt_handle,
            #[cfg(test)]
            in_commit_pause: std::sync::Mutex::new(None),
        }
    }

    /// Synchronously closes admission on the first poll of `shutdown()`. Returns `true` when an
    /// already-admitted fallback commit is in flight and should be awaited via [`Self::wait_drained`].
    pub(crate) fn close_for_shutdown(&self) -> bool {
        let mut state = lock(&self.state);
        state.closed = true;
        self.shutdown_entered.store(true, Ordering::SeqCst);
        state.in_flight > 0
    }

    /// Asynchronously waits until every already-admitted in-flight fallback commit finishes.
    pub(crate) async fn wait_drained(&self) {
        loop {
            let notified = self.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if lock(&self.state).in_flight == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Closes admission and waits for any executing commit before returning. An admitted
    /// worker that has not acquired `execution` yet sees `engine_dropped` and refuses to commit.
    /// Never hold `state` while joining: the worker's drain guard needs it on exit.
    pub(crate) fn close_for_drop(&self) {
        let in_flight = {
            let mut state = lock(&self.state);
            state.closed = true;
            self.engine_dropped.store(true, Ordering::SeqCst);
            state.in_flight
        };
        if in_flight > 0 {
            self.interrupt_handle.interrupt();
        }
        // SQLite interrupt has no effect between statements. Join even if its final ownership
        // check already passed, so no worker can execute COMMIT after this method returns.
        let _execution = lock(&self.execution);
    }

    /// Atomically checks that admission is still open, constructs the provider `steer_turn`
    /// future, and executes its first poll before releasing the tiny leaf mutex so neither
    /// `Drop` nor `shutdown()` can finish between the final gate check and `steer_turn` starting.
    pub(crate) async fn admit_and_start_steer_turn<'a, R>(
        &self,
        start: impl FnOnce() -> conn_provider::BoxFuture<'a, R>,
    ) -> Result<R, &'static str> {
        let mut start = Some(start);
        let mut fut: Option<conn_provider::BoxFuture<'a, R>> = None;
        std::future::poll_fn(|cx| {
            if let Some(start) = start.take() {
                let state = lock(&self.state);
                if self.engine_dropped.load(Ordering::Acquire) {
                    return std::task::Poll::Ready(Err("engine dropped"));
                }
                if state.closed || self.shutdown_entered.load(Ordering::Acquire) {
                    return std::task::Poll::Ready(Err("shutdown entered"));
                }
                let mut f = start();
                return match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(out) => std::task::Poll::Ready(Ok(out)),
                    std::task::Poll::Pending => {
                        fut = Some(f);
                        std::task::Poll::Pending
                    }
                };
            }
            match fut
                .as_mut()
                .expect("steer future initialized on first poll")
                .as_mut()
                .poll(cx)
            {
                std::task::Poll::Ready(out) => std::task::Poll::Ready(Ok(out)),
                std::task::Poll::Pending => std::task::Poll::Pending,
            }
        })
        .await
    }
}

impl crate::guard::CommitGate for SteerFallbackCommitGate {
    fn commit_if_open(&self, commit: &mut dyn FnMut()) -> crate::guard::CommitDecision {
        {
            let mut state = lock(&self.state);
            if state.closed
                || self.shutdown_entered.load(Ordering::Acquire)
                || self.engine_dropped.load(Ordering::Acquire)
            {
                return crate::guard::CommitDecision::Refused;
            }
            state.in_flight += 1;
        }
        struct InFlightGuard<'a>(&'a SteerFallbackCommitGate);
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                let done = {
                    let mut state = lock(&self.0.state);
                    state.in_flight -= 1;
                    state.closed && state.in_flight == 0
                };
                if done {
                    self.0.drained.notify_waiters();
                }
            }
        }
        let _guard = InFlightGuard(self);
        #[cfg(test)]
        {
            let pause = lock(&self.in_commit_pause).take();
            if let Some((paused, release)) = pause {
                let _ = paused.send(());
                let _ = release.recv();
            }
        }
        // Keep the drop check and the entire synchronous commit in one critical section.
        // `state` stays free, so shutdown can close admission and drain asynchronously.
        let _execution = lock(&self.execution);
        if self.engine_dropped.load(Ordering::Acquire) {
            return crate::guard::CommitDecision::Refused;
        }
        commit();
        crate::guard::CommitDecision::Committed
    }

    fn wait_until_open(&self) -> conn_provider::BoxFuture<'static, bool> {
        let closed = lock(&self.state).closed;
        let open = !closed
            && !self.shutdown_entered.load(Ordering::Acquire)
            && !self.engine_dropped.load(Ordering::Acquire);
        Box::pin(async move { open })
    }
}

/// RAII abort guard for the overlapped Turn-1 baseline capture task so any early `?` return
/// cancels the spawned task before the workspace `lease` drops.
struct EarlyBaselineGuard {
    scope_id: String,
    cwd: String,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl EarlyBaselineGuard {
    fn into_handle(mut self) -> tokio::task::JoinHandle<()> {
        self.handle.take().expect("early baseline handle present")
    }
}

impl Drop for EarlyBaselineGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod early_baseline_guard_tests {
    use super::EarlyBaselineGuard;

    #[tokio::test(flavor = "current_thread")]
    async fn aborts_spawned_task_when_dropped_without_await() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let guard = EarlyBaselineGuard {
            scope_id: "scope:1".to_owned(),
            cwd: "/tmp".to_owned(),
            handle: Some(tokio::spawn(async move {
                let _keep = tx;
                std::future::pending::<()>().await;
            })),
        };
        drop(guard);
        assert!(
            rx.await.is_err(),
            "dropping EarlyBaselineGuard must abort the task and release its resources"
        );
    }
}
