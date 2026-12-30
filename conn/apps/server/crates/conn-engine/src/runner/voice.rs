//! Realtime voice calls: one per thread, on the thread's own provider session.
//!
//! A call is a reservation in [`VoiceCalls`], which lives in memory only: a call ends with
//! this process. It is taken and checked under the store lock, where commands decide too, so
//! a call starts only on an idle thread and nothing slips in beside it. While it stands:
//!
//! - what a person sends is refused as busy before it is recorded, so the same command goes
//!   through after the call ([`admit_command`]);
//! - what agents, schedules and the server send waits in the queue;
//! - a turn the call itself starts runs as an ordinary run
//!   ([`conn_provider::voice::VOICE_DELIVERY`]).
//!
//! A call can end with work the provider accepted and has not started. The thread is not idle
//! then: that work comes first, and everything else waits for its run ([`VoiceCalls::works`]).
//! The session also stays a moment for the last words ([`VoiceCalls::lingers`]).
//!
//! The signaling and the call's id go to the caller's stream and nowhere else.
//!
//! One clock and one hang-up cover the call from its acceptance on. Whatever is still being
//! opened or loaded when the caller leaves is given up: dropping a load sends nothing more, and
//! what must run to its end (a checkout, a session opening) finishes on a task of its own that
//! takes nothing from the thread's next user.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};

use conn_contract::{ProviderThread, from_json, to_json};
use conn_provider::voice::{
    LINGER, MAX_SEED_ITEMS, MAX_SEED_TOKENS, Sdp, SeedItem, Speaker, StartVoiceInput, VoiceCall,
    VoiceEnd, VoiceEvent, VoiceRefusal, estimated_tokens,
};
use conn_provider::{EnsureThreadInput, ResumeThreadInput, RuntimePolicy};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, mpsc},
    time::{Instant, timeout_at},
};

use super::{Inner, LiveThread, is_subagent, lock, native_history, thread_load_key};
use crate::commands::{CommandError, active_run, is_non_human, start_next_queued};
use crate::store::{Draft, StoreResult, Tx};
use crate::{EngineError, Subscription};

/// Calls at once on this server.
const MAX_CALLS: usize = 32;
/// One message takes at most this much of the seed, so the last exchange always fits.
const MAX_MESSAGE_TOKENS: usize = MAX_SEED_TOKENS / 4;

const BUSY: &str = "A voice call is using this thread. Hang up, then try again.";

struct Call {
    call_id: String,
    owner: u64,
    hang_up: Arc<Notify>,
}

/// What a finished call left, by the call's id.
struct Left {
    call_id: String,
    works: bool,
}

/// The calls that hold a thread, by thread, and what finished ones left.
#[derive(Default)]
pub(crate) struct VoiceCalls(Mutex<HashMap<String, Call>>, Mutex<HashMap<String, Left>>);

impl VoiceCalls {
    pub(crate) fn holds(&self, thread_id: &str) -> bool {
        lock(&self.0).contains_key(thread_id)
    }

    /// Hangs up a call: `None` when `call_id` is not the thread's, `Some(false)` when another
    /// connection owns it.
    fn hang_up(&self, thread_id: &str, call_id: &str, owner: u64) -> Option<bool> {
        let calls = lock(&self.0);
        let call = calls.get(thread_id).filter(|c| c.call_id == call_id)?;
        if call.owner != owner {
            return Some(false);
        }
        call.hang_up.notify_one();
        Some(true)
    }

    pub(crate) fn works(&self, thread_id: &str) -> bool {
        lock(&self.1).get(thread_id).is_some_and(|left| left.works)
    }

    pub(crate) fn lingers(&self, thread_id: &str) -> bool {
        lock(&self.1).contains_key(thread_id)
    }

    fn leave(&self, thread_id: &str, call_id: &str, works: bool) {
        let left = Left {
            call_id: call_id.to_owned(),
            works,
        };
        lock(&self.1).insert(thread_id.to_owned(), left);
    }

    /// What `call_id` left is dealt with. A later call's stays.
    fn clear(&self, thread_id: &str, call_id: &str) {
        let mut left = lock(&self.1);
        if left.get(thread_id).is_some_and(|l| l.call_id == call_id) {
            left.remove(thread_id);
        }
    }

    pub(crate) fn hang_up_owner(&self, owner: u64) {
        for call in lock(&self.0).values().filter(|c| c.owner == owner) {
            call.hang_up.notify_one();
        }
    }
}

/// A thread held for one call. Dropping it frees the thread and starts what waited.
struct Reservation {
    inner: Weak<Inner>,
    thread_id: String,
    call_id: String,
    hang_up: Arc<Notify>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        lock(&inner.voice.0).remove(&self.thread_id);
        let thread_id = std::mem::take(&mut self.thread_id);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { inner.release_called_thread(thread_id).await });
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    Busy,
    NotFound,
    NotOwner,
    Unsupported,
    InvalidOffer,
    Unavailable,
}

struct Refusal(Reason, String);

impl Refusal {
    fn new(reason: Reason, message: &str) -> Self {
        Self(reason, message.to_owned())
    }

    fn into_error(self, thread_id: &str) -> EngineError<Value> {
        let reason = match self.0 {
            Reason::Busy => "busy",
            Reason::NotFound => "not_found",
            Reason::NotOwner => "not_owner",
            Reason::Unsupported => "unsupported",
            Reason::InvalidOffer => "invalid_offer",
            Reason::Unavailable => "unavailable",
        };
        EngineError::Rejected(json!({
            "_tag": "OrchestrationVoiceCallError", "threadId": thread_id, "reason": reason,
            "retryable": self.0 == Reason::Busy, "message": self.1,
        }))
    }
}

/// What the call needs from the store, read when it took the thread.
struct Admitted {
    reservation: Reservation,
    thread: Value,
    provider_thread: Option<Value>,
    seed: Vec<SeedItem>,
    cwd: Option<String>,
    worktree: Option<crate::ThreadWorktree>,
    folder: Option<String>,
}

/// Whether `run` shows a turn that a voice call started.
pub(crate) fn is_voice_run(tx: &Tx<'_>, thread_id: &str, run: &Value) -> StoreResult<bool> {
    let Some(message) = run["userMessageId"].as_str() else {
        return Ok(false);
    };
    Ok(tx.entity(thread_id, "messages", message)?.is_some_and(|m| {
        m["creationSource"] == "provider" && m["notification"]["source"]["kind"] == "voice"
    }))
}

/// Refuses what would take or change the thread under a call. Not recorded: the same command
/// goes through once the call ended.
pub(crate) fn admit_command(tx: &Tx<'_>, command: &Value) -> Result<(), CommandError> {
    let kind = command["type"].as_str().unwrap_or_default();
    let field = if kind == "thread.merge_back" {
        "targetThreadId"
    } else {
        "threadId"
    };
    let Some(thread_id) = command[field].as_str() else {
        return Ok(());
    };
    let calling = tx.voice_call(thread_id);
    if !calling && !tx.voice_work(thread_id) {
        return Ok(());
    }
    let switches = |selection: &Value| -> StoreResult<bool> {
        let instance = &crate::commands::normalize_model_selection(selection)["instanceId"];
        Ok(instance.is_string()
            && tx
                .thread(thread_id)?
                .is_some_and(|t| t["modelSelection"]["instanceId"] != *instance))
    };
    let busy = match kind {
        // A steer the provider declined was accepted before the call; it waits in the queue.
        "message.dispatch" => {
            !is_non_human(command) && command["steerFollowUpOfRunId"].as_str().is_none()
        }
        "queue.resume"
        | "queued-run.start"
        | "queued-message.promote-to-steer"
        | "checkpoint.rollback"
        | "thread.merge_back"
        | "provider.switch"
        | "thread.auto-settle"
        // The call's turns run with the permissions it started with.
        | "thread.runtime-mode.set"
        | "thread.interaction-mode.set" => true,
        "thread.model-selection.set" => switches(&command["modelSelection"])?,
        "thread.metadata.update" => {
            command["continuation"].is_object()
                || command.get("worktreePath").is_some()
                || switches(&command["modelSelection"])?
        }
        "runtime-request.respond" => crate::engine::answers_with_message(tx, command)?,
        _ => false,
    };
    // Without a call, text and queued messages wait in the queue instead.
    let queues = matches!(
        kind,
        "message.dispatch"
            | "queue.resume"
            | "queued-run.start"
            | "queued-message.promote-to-steer"
            | "runtime-request.respond"
    );
    if busy && (calling || !queues) {
        return Err(CommandError::Busy(BUSY.to_owned()));
    }
    Ok(())
}

/// The text, or as much of its start as fits in `tokens`.
fn fitted(text: &str, tokens: usize) -> String {
    if estimated_tokens(text) <= tokens {
        return text.to_owned();
    }
    let ellipsis = '…';
    let room = (tokens * 4).saturating_sub(ellipsis.len_utf8());
    let end = text
        .char_indices()
        .map(|(at, c)| at + c.len_utf8())
        .take_while(|end| *end <= room)
        .last()
        .unwrap_or(0);
    let mut fitted = text.get(..end).unwrap_or_default().to_owned();
    fitted.push(ellipsis);
    fitted
}

/// The recent words of the thread's user and assistant, oldest first, within the provider's
/// limits. Only this thread's visible messages since its last fresh start count: no notices,
/// tools, reasoning, attachments or other agents' messages, and no credentials.
fn seed(tx: &Tx<'_>, thread_id: &str) -> StoreResult<Vec<SeedItem>> {
    let runs = tx.entities(thread_id, "runs")?;
    let user_items = tx.entities_where(thread_id, "turnItems", "type", "user_message")?;
    let boundary = crate::fresh::boundary(&runs, &user_items);
    let cleared: std::collections::HashSet<&str> = runs
        .iter()
        .filter(|run| run["ordinal"].as_u64().unwrap_or(0) < boundary)
        .filter_map(|run| run["id"].as_str())
        .collect();
    // A row without a run (speech) is placed by the first item of the fresh run.
    let cleared_through = user_items
        .iter()
        .filter(|item| item["freshContext"] == true)
        .filter(|item| {
            runs.iter()
                .any(|run| run["id"] == item["runId"] && run["ordinal"].as_u64() == Some(boundary))
        })
        .filter_map(|item| item["ordinal"].as_i64())
        .min()
        .unwrap_or(i64::MIN);
    let visible = crate::visibility::Visibility::new(&runs, &[]);
    let mut statement = tx
        .sql()
        .prepare_cached(
            "SELECT body FROM entities INDEXED BY turn_items_in_order
             WHERE thread_id = ?1 AND kind = 'turnItems'
               AND json_extract(body, '$.type') IN ('user_message', 'assistant_message')
             ORDER BY ordinal DESC, id DESC",
        )
        .map_err(crate::store::err)?;
    let mut rows = statement.query([thread_id]).map_err(crate::store::err)?;
    let mut items = Vec::new();
    let mut left = MAX_SEED_TOKENS;
    while items.len() < MAX_SEED_ITEMS
        && left > 0
        && let Some(row) = rows.next().map_err(crate::store::err)?
    {
        let body: String = row.get(0).map_err(crate::store::err)?;
        let Ok(item) = serde_json::from_str::<Value>(&body) else {
            continue;
        };
        let role = match item["type"].as_str() {
            Some("user_message") if item["createdBy"] == "user" => Speaker::User,
            Some("assistant_message") if item["streaming"] != true => Speaker::Assistant,
            _ => continue,
        };
        let shown = visible.shows(&item)
            && match item["runId"].as_str() {
                Some(run) => !cleared.contains(run),
                None => item["ordinal"].as_i64().unwrap_or(i64::MAX) >= cleared_through,
            };
        if !shown {
            continue;
        }
        let text = conn_provider_support::redact::redact(item["text"].as_str().unwrap_or_default());
        if text.is_empty() {
            continue;
        }
        let text = fitted(&text, left.min(MAX_MESSAGE_TOKENS));
        left = left.saturating_sub(estimated_tokens(&text));
        items.push(SeedItem { role, text });
    }
    items.reverse();
    Ok(items)
}

impl Inner {
    /// `orchestration.startVoiceCall` for the connection `owner`. The stream is the call:
    /// dropping it hangs up. Its items are the contract's `OrchestrationVoiceCallItem`.
    pub(crate) async fn start_voice_call(
        self: &Arc<Self>,
        owner: u64,
        thread_id: String,
        offer: String,
    ) -> Result<Subscription<Value, Value>, EngineError<Value>> {
        let refuse = |refusal: Refusal| refusal.into_error(&thread_id);
        let Some(offer) = Sdp::new(offer) else {
            return Err(refuse(Refusal::new(
                Reason::InvalidOffer,
                "The call offer is empty or too large.",
            )));
        };
        if self.shutting_down() {
            return Err(refuse(Refusal::new(
                Reason::Unavailable,
                "Conn Server is stopping.",
            )));
        }
        if let Some(host) = &self.host {
            host.refresh_settings().await;
        }
        let gate = self.lock_thread(&thread_id).await;
        let (inner, id) = (Arc::clone(self), thread_id.clone());
        let admitted = self
            .db(move |store| {
                let tx = store.tx()?;
                let admitted = inner.admit_voice_call(&tx, &id, owner);
                tx.rollback();
                match admitted {
                    Ok(admitted) => Ok(Ok(admitted)),
                    Err(Denied::Refused(refusal)) => Ok(Err(refusal)),
                    Err(Denied::Store(error)) => Err(error),
                }
            })
            .await
            .map_err(EngineError::Internal)?
            .map_err(refuse)?;
        drop(gate);
        let (events, receiver) = mpsc::channel(4);
        let _ = events.try_send(Ok(
            json!({"type": "accepted", "callId": admitted.reservation.call_id}),
        ));
        tokio::spawn(Arc::clone(self).run_voice_call(admitted, offer, events));
        Ok(receiver)
    }

    /// `orchestration.stopVoiceCall`. A call that already ended is no error.
    pub(crate) fn stop_voice_call(
        &self,
        owner: u64,
        thread_id: &str,
        call_id: &str,
    ) -> Result<Value, EngineError<Value>> {
        match self.voice.hang_up(thread_id, call_id, owner) {
            Some(false) => Err(Refusal::new(
                Reason::NotOwner,
                "Another connection owns this call.",
            )
            .into_error(thread_id)),
            stopped => Ok(json!({"stopping": stopped.is_some()})),
        }
    }

    fn admit_voice_call(
        self: &Arc<Self>,
        tx: &Tx<'_>,
        thread_id: &str,
        owner: u64,
    ) -> Result<Admitted, Denied> {
        let refused = |reason, message: &str| Denied::Refused(Refusal::new(reason, message));
        let Some(thread) = tx.thread(thread_id)?.filter(|t| t["deletedAt"].is_null()) else {
            return Err(refused(Reason::NotFound, "This thread does not exist."));
        };
        if let Some(archived) = crate::send_refusal(&thread) {
            return Err(refused(Reason::Unavailable, &archived));
        }
        let instance = thread["modelSelection"]["instanceId"]
            .as_str()
            .unwrap_or_default();
        if tx.driver(instance).as_deref() != Some("codex") {
            return Err(refused(
                Reason::Unsupported,
                "Voice calls need a Codex thread.",
            ));
        }
        if conn_provider::task_review(thread_id) {
            return Err(refused(
                Reason::Unsupported,
                "A review thread takes no voice calls.",
            ));
        }
        if let Some(host) = &self.host
            && !host.provider_instance_enabled(thread["projectId"].as_str(), instance)
        {
            return Err(refused(
                Reason::Unavailable,
                "This provider is turned off for the project.",
            ));
        }
        if tx.voice_call(thread_id) {
            return Err(refused(Reason::Busy, "This thread is already in a call."));
        }
        if active_run(tx, thread_id)?.is_some() {
            return Err(refused(
                Reason::Busy,
                "The agent is working. Call when it is done.",
            ));
        }
        // A subagent at work has no run: its parent's session follows it.
        if crate::membership::native_work_active(tx, &thread)? {
            return Err(refused(
                Reason::Busy,
                "This agent is working. Call when it is done.",
            ));
        }
        if tx.voice_work(thread_id) {
            return Err(refused(
                Reason::Busy,
                "The agent still starts on what you said last. Call when it is done.",
            ));
        }
        // Every call can leave a load the provider never answers, so both count to one bound.
        let abandoned = self
            .providers
            .resolve(instance)
            .map_or(0, |provider| provider.abandoned_loads());
        if abandoned > 0 && lock(&self.voice.0).len() + abandoned >= MAX_CALLS {
            return Err(refused(
                Reason::Busy,
                "Codex does not answer new calls right now. Try again later.",
            ));
        }
        if tx.closing_session(thread_id)? {
            return Err(refused(
                Reason::Busy,
                "The thread's last session is closing. Try again.",
            ));
        }
        let provider_thread = callable_thread(tx, &thread, instance)?;
        if provider_thread
            .as_ref()
            .is_some_and(|pt| pt["goal"]["status"] == "active")
        {
            return Err(refused(
                Reason::Busy,
                "This thread works on a goal. Pause it, then call.",
            ));
        }
        let directory = crate::directory::resolve_with(&thread, |project| {
            Ok::<_, String>(
                tx.project(project)?
                    .and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned)),
            )
        })?
        .map_err(|e| refused(Reason::Unavailable, &e))?;
        let cwd = directory.cwd().map(str::to_owned);
        let folder = directory.folder().map(str::to_owned);
        let worktree = match directory {
            crate::directory::ThreadDirectory::Worktree(worktree) => Some(worktree),
            _ => None,
        };
        let seed = seed(tx, thread_id)?;
        let call_id = format!("voice-call:{}", conn_support::uuid_v4());
        let hang_up = Arc::new(Notify::new());
        {
            let mut calls = lock(&self.voice.0);
            if calls.len() >= MAX_CALLS {
                return Err(refused(Reason::Busy, "This server has too many calls."));
            }
            calls.insert(
                thread_id.to_owned(),
                Call {
                    call_id: call_id.clone(),
                    owner,
                    hang_up: Arc::clone(&hang_up),
                },
            );
        }
        Ok(Admitted {
            reservation: Reservation {
                inner: Arc::downgrade(self),
                thread_id: thread_id.to_owned(),
                call_id,
                hang_up,
            },
            thread,
            provider_thread,
            seed,
            cwd,
            worktree,
            folder,
        })
    }

    /// The call from its reservation to its end. It outlives a caller that goes away until the
    /// provider freed the native thread.
    async fn run_voice_call(
        self: Arc<Self>,
        admitted: Admitted,
        offer: Sdp,
        events: mpsc::Sender<Result<Value, Value>>,
    ) {
        let thread_id = admitted.reservation.thread_id.clone();
        let call_id = admitted.reservation.call_id.clone();
        let hang_up = Arc::clone(&admitted.reservation.hang_up);
        let item = |mut fields: Value| {
            fields["callId"] = json!(call_id);
            Ok(fields)
        };
        let deadline = Instant::now() + self.voice_setup_timeout;
        let opened = {
            let open = self.open_voice_call(&admitted, offer, deadline);
            tokio::select! {
                biased;
                () = hang_up.notified() => Err(VoiceEnd::HungUp),
                () = events.closed() => Err(VoiceEnd::HungUp),
                opened = timeout_at(deadline, open) => {
                    opened.unwrap_or(Err(VoiceEnd::TimedOut))
                }
            }
        };
        let (end, session) = match opened {
            Err(end) => (end, None),
            Ok((session, mut call)) => {
                let mut hung_up = false;
                let end = loop {
                    tokio::select! {
                        biased;
                        () = hang_up.notified(), if !hung_up => {
                            hung_up = true;
                            call.hang_up.notify_one();
                        }
                        () = events.closed(), if !hung_up => {
                            hung_up = true;
                            call.hang_up.notify_one();
                        }
                        event = call.events.recv() => match event {
                            Some(VoiceEvent::Answer(answer)) => {
                                let _ = events.try_send(item(
                                    json!({"type": "answer", "answerSdp": answer.into_inner()}),
                                ));
                            }
                            Some(VoiceEvent::Ended(end)) => break end,
                            None => break VoiceEnd::ProviderLost,
                        }
                    }
                };
                session.0.touch(self.clock.now_millis());
                (end, Some(session))
            }
        };
        if self.live_thread(&thread_id).is_some() {
            // What was said is stored before the thread is free.
            self.events_stored(&thread_id).await;
        }
        if let Some(session) = &session {
            let works = session.0.session.voice_work_waits();
            self.voice.leave(&thread_id, &call_id, works);
        }
        drop(admitted);
        let reason = match end {
            VoiceEnd::HungUp => "hung_up",
            VoiceEnd::Closed => "closed",
            VoiceEnd::TimedOut => "timed_out",
            VoiceEnd::Unsupported => "unsupported",
            VoiceEnd::ProviderLost => "provider_lost",
            VoiceEnd::Failed => "failed",
        };
        let _ = events.try_send(item(json!({"type": "ended", "reason": reason})));
        let Some(session) = session else {
            return;
        };
        drop(events);
        let provider = &session.0.session;
        provider
            .settle_voice_work(LINGER, self.voice_work_timeout)
            .await;
        // A turn that came asked for its run by now, so the thread stays at work without a gap.
        if self.live_thread(&thread_id).is_some() {
            self.events_stored(&thread_id).await;
        }
        self.voice.clear(&thread_id, &call_id);
        self.release_called_thread(thread_id).await;
    }

    /// The thread is free of a call, or of what one left. As at a run's end: a settled thread
    /// keeps no session, then the queue goes on.
    async fn release_called_thread(self: &Arc<Self>, thread_id: String) {
        if self.shutting_down() {
            return;
        }
        let released = self
            .write(move |tx| {
                let mut effects: Vec<crate::commands::Effect> =
                    crate::families::close_settled(tx, &thread_id)?
                        .into_iter()
                        .collect();
                effects.extend(start_next_queued(tx, &thread_id, None)?);
                tx.enqueue(None, &effects)
            })
            .await;
        if let Err(e) = released {
            eprintln!("conn-engine: could not start queued work after a call: {e}");
        }
    }

    /// The thread's session with its native thread loaded, as a turn start prepares it, and the
    /// call on it. Safe to drop at any point.
    async fn open_voice_call(
        self: &Arc<Self>,
        admitted: &Admitted,
        offer: Sdp,
        deadline: Instant,
    ) -> Result<(CallHold, VoiceCall), VoiceEnd> {
        let thread = &admitted.thread;
        let model_selection: conn_contract::ModelSelection =
            from_json(thread["modelSelection"].clone()).map_err(|_| failed("read its model"))?;
        let mut runtime_policy: RuntimePolicy = from_json(json!({
            "runtimeMode": thread["runtimeMode"],
            "interactionMode": thread["interactionMode"],
            "cwd": admitted.cwd,
        }))
        .map_err(|_| failed("read its policy"))?;
        if let Some(policy) = &self.policy_override {
            if admitted.folder.is_some() && policy.cwd.is_some() && policy.cwd != admitted.folder {
                return Err(failed("run in the folder its policy override names"));
            }
            policy.apply(&mut runtime_policy);
        }
        let wanted = Wanted(Arc::new(AtomicBool::new(true)));
        let opening = tokio::spawn(Arc::clone(self).open_called_session(
            Opening {
                thread: thread.clone(),
                worktree: admitted.worktree.clone(),
                folder: admitted.folder.clone(),
                model_selection: model_selection.clone(),
                runtime_policy: runtime_policy.clone(),
            },
            Arc::clone(&wanted.0),
        ));
        let live = opening.await.map_err(|_| failed("open its session"))??;
        // From here on the idle reaper leaves the session alone.
        let hold = CallHold::new(live);
        let call = self
            .start_on_session(
                &hold.0,
                admitted,
                offer,
                model_selection,
                runtime_policy,
                deadline,
            )
            .await?;
        Ok((hold, call))
    }

    /// The thread's session in its folder. It runs to its end even when the call is given up,
    /// but once nobody wants it (`wanted`) it closes and opens nothing: the thread may have
    /// another user by then.
    async fn open_called_session(
        self: Arc<Self>,
        opening: Opening,
        wanted: Arc<AtomicBool>,
    ) -> Result<Arc<LiveThread>, VoiceEnd> {
        let Opening {
            thread,
            worktree,
            folder,
            model_selection,
            runtime_policy,
        } = opening;
        let thread_id = thread["id"].as_str().unwrap_or_default();
        let instance = thread["modelSelection"]["instanceId"]
            .as_str()
            .unwrap_or_default();
        let _lease = match (&self.checkpoints, &runtime_policy.cwd) {
            (Some(locks), Some(cwd)) => Some(locks.workspace(cwd).await),
            _ => None,
        };
        if let Some(worktree) = worktree
            && self.ensure_worktree(worktree).await.is_err()
        {
            return Err(failed("find its worktree"));
        }
        let mut folder_identity = None;
        if let Some(folder) = &folder {
            crate::directory::verify_folder_async(folder.clone())
                .await
                .map_err(|_| failed("use its folder"))?;
            folder_identity = crate::directory::folder_identity_async(folder.clone()).await;
        }
        if !wanted.load(Ordering::SeqCst) {
            return Err(VoiceEnd::HungUp);
        }
        if let Some(live) = self.live_thread(thread_id) {
            let stale = live.instance != instance
                || live.subagent != is_subagent(&thread)
                || (folder.is_some()
                    && live
                        .folder_identity
                        .is_none_or(|seen| Some(seen) != folder_identity));
            if !stale {
                return Ok(live);
            }
            if live.has_background_work() {
                return Err(failed("replace a session with background work"));
            }
            self.close_session(thread_id).await;
        }
        if self.shutting_down() {
            return Err(VoiceEnd::ProviderLost);
        }
        if !wanted.load(Ordering::SeqCst) {
            return Err(VoiceEnd::HungUp);
        }
        // Stored with the session, so it says nothing of the call.
        let session_id = format!(
            "provider-session:{thread_id}:voice:{}",
            conn_support::uuid_v4()
        );
        self.open_live(
            thread_id,
            instance,
            &session_id,
            &model_selection,
            &runtime_policy,
        )
        .await
        .map_err(|_| failed("open its session"))?
        .ok_or(VoiceEnd::ProviderLost)
    }

    async fn start_on_session(
        self: &Arc<Self>,
        live: &Arc<LiveThread>,
        admitted: &Admitted,
        offer: Sdp,
        model_selection: conn_contract::ModelSelection,
        runtime_policy: RuntimePolicy,
        deadline: Instant,
    ) -> Result<VoiceCall, VoiceEnd> {
        let thread_id = admitted.reservation.thread_id.as_str();
        live.touch(self.clock.now_millis());
        let unloaded = |_: conn_provider::ProviderError| failed("load its thread");
        let known = lock(&live.state).provider_thread.clone();
        let stored = match (known, &admitted.provider_thread) {
            (Some(known), _) => Some(known),
            (None, Some(row)) => Some(from_json(row.clone()).map_err(|_| VoiceEnd::Failed)?),
            (None, None) => None,
        };
        let key = |thread: &ProviderThread| {
            thread_load_key(
                live.session.as_ref(),
                thread,
                &model_selection,
                &runtime_policy,
            )
        };
        let loaded = match stored {
            Some(stored) if lock(&live.loaded_key).as_deref() == Some(key(&stored).as_str()) => {
                stored
            }
            Some(stored) => live
                .session
                .resume_thread(ResumeThreadInput {
                    provider_thread: stored,
                    thread_id: Some(thread_id.into()),
                    model_selection: Some(model_selection.clone()),
                    runtime_policy: Some(runtime_policy.clone()),
                })
                .await
                .map_err(unloaded)?,
            None => live
                .session
                .ensure_thread(EnsureThreadInput {
                    thread_id: thread_id.into(),
                    title: admitted.thread["title"].as_str().map(str::to_owned),
                    model_selection: model_selection.clone(),
                    runtime_policy: runtime_policy.clone(),
                    existing_provider_thread: None,
                })
                .await
                .map_err(unloaded)?,
        };
        *lock(&live.loaded_key) = Some(key(&loaded));
        let provider_thread = self
            .store_called_thread(thread_id, &live.instance, to_json(&loaded))
            .await
            .map_err(|_| failed("store its thread"))?;
        let provider_thread: ProviderThread =
            from_json(provider_thread).map_err(|_| VoiceEnd::Failed)?;
        lock(&live.state).provider_thread = Some(provider_thread.clone());
        live.session
            .start_voice_call(StartVoiceInput {
                thread_id: thread_id.into(),
                provider_thread,
                offer,
                seed: admitted.seed.clone(),
                model_selection,
                runtime_policy,
                deadline,
            })
            .await
            .map_err(|refusal| match refusal {
                VoiceRefusal::Unsupported => VoiceEnd::Unsupported,
                VoiceRefusal::Busy | VoiceRefusal::Unavailable => VoiceEnd::Failed,
            })
    }

    /// The provider thread's row on its session, active on the thread, as a turn start stores
    /// it. The goal the store has is newer than the session's copy.
    async fn store_called_thread(
        &self,
        thread_id: &str,
        instance: &str,
        mut row: Value,
    ) -> Result<Value, String> {
        row["providerInstanceId"] = json!(instance);
        if row["appThreadId"].is_null() {
            row["appThreadId"] = json!(thread_id);
        }
        let id = thread_id.to_owned();
        self.write(move |tx| {
            let row_id = row["id"].as_str().unwrap_or_default().to_owned();
            if let Some(stored) = tx.entity(&id, "providerThreads", &row_id)?
                && let Some(goal) = stored.get("goal")
            {
                row["goal"] = goal.clone();
            }
            row["updatedAt"] = json!(tx.now());
            tx.append(Draft::new(&id, "provider-thread.updated", row.clone()).payload_instance())?;
            if let Some(mut thread) = tx.thread(&id)?
                && thread["activeProviderThreadId"] != row["id"]
            {
                thread["activeProviderThreadId"] = row["id"].clone();
                tx.append(Draft::new(&id, "thread.metadata-updated", thread).payload_instance())?;
            }
            Ok(row)
        })
        .await
    }
}

/// Names the step only: a provider's own words never reach a log.
fn failed(what: &str) -> VoiceEnd {
    eprintln!("conn-engine: a voice call could not {what}");
    VoiceEnd::Failed
}

/// Marks the session as in a call; dropping it lets the idle reaper have it again.
struct CallHold(Arc<LiveThread>);

impl CallHold {
    fn new(live: Arc<LiveThread>) -> Self {
        lock(&live.state).voice += 1;
        Self(live)
    }
}

impl Drop for CallHold {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.voice = state.voice.saturating_sub(1);
    }
}

/// True until dropped: whether the call that asked for a session still waits for it.
struct Wanted(Arc<AtomicBool>);

impl Drop for Wanted {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

struct Opening {
    thread: Value,
    worktree: Option<crate::ThreadWorktree>,
    folder: Option<String>,
    model_selection: conn_contract::ModelSelection,
    runtime_policy: RuntimePolicy,
}

enum Denied {
    Refused(Refusal),
    Store(String),
}

impl From<String> for Denied {
    fn from(error: String) -> Self {
        Self::Store(error)
    }
}

/// The provider thread a call continues, or `None` for a thread that never ran. A conversation
/// that the next text turn has to rebuild first (another provider's, a fork's, a lost one)
/// cannot start with a call.
fn callable_thread(tx: &Tx<'_>, thread: &Value, instance: &str) -> Result<Option<Value>, Denied> {
    let thread_id = thread["id"].as_str().unwrap_or_default();
    let text_first = || {
        Denied::Refused(Refusal::new(
            Reason::Unavailable,
            "Send a text message in this thread first, then call.",
        ))
    };
    if crate::fork::pending_fork(tx, thread_id)?.is_some()
        || !crate::merge_back::pending(tx, thread_id)?.is_empty()
        || crate::commands::worktree_setup_pending(tx, thread_id)?
        || tx
            .entities(thread_id, "contextHandoffs")?
            .iter()
            .any(|handoff| handoff["delivery"]["status"] == "pending")
    {
        return Err(text_first());
    }
    let Some(active) = thread["activeProviderThreadId"].as_str() else {
        if tx.has(thread_id, "runs")? || !thread["forkedFrom"].is_null() {
            return Err(text_first());
        }
        return Ok(None);
    };
    let row = tx
        .entity(thread_id, "providerThreads", active)?
        .ok_or_else(text_first)?;
    let ready = row["providerInstanceId"] == instance
        && row["nativeThreadRef"]["nativeId"].is_string()
        && row["status"] != "error"
        && row["nativeMetadata"]["connRestoreKeptHistory"] != true
        && !native_history::abandoned_native_session(tx, thread_id, &row)?
        && crate::fresh::conversation_thread(tx, thread_id, row.clone())?["id"] == row["id"];
    if ready {
        Ok(Some(row))
    } else {
        Err(text_first())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_cut_between_characters_within_its_share() {
        assert_eq!(fitted("short", 100), "short");
        for text in ["a".repeat(100), "\u{1f600}".repeat(50), "é".repeat(77)] {
            let cut = fitted(&text, 10);
            assert!(estimated_tokens(&cut) <= 10 && cut.ends_with('…'), "{cut}");
            assert!(text.starts_with(cut.trim_end_matches('…')) && cut.len() > 30);
        }
    }
}
