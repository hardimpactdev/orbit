//! Voice calls: one at a time on a thread, held by one client connection, on the thread's own
//! native Codex conversation.
//!
//! A call lives in memory only. Its SDP goes from the owner to the provider and back, and
//! nothing about it is stored, logged or sent to another subscriber. [`VoiceCalls`] is read
//! under the store lock, so a call and a turn never start beside each other: a person's send
//! is refused while the call runs ([`crate::commands::admit_beside_call`]), and other work
//! queues until it ends.
//!
//! One task owns each call from its admission to the provider's release. Dropping the event
//! receiver, as a closed connection does, stops the call as [`Inner::stop_voice_call`] does.
//! From then on the provider hears no offer, and the thread is free at once: a session that is
//! still opening or loading finishes on its own ([`Inner::load_for_call`]), and the next turn
//! or call waits for it. Only the owner's own task holds the offer, and it drops it as it gives
//! up; a call that gives up while it waits for another's load leaves nothing behind.
//!
//! A call starts from the thread's newest messages ([`recent_history`]), which are only read:
//! nothing of them is stored again. They are read when the provider is about to send the offer,
//! as the last words of an earlier call may come late. What is said in the call arrives as
//! ordinary messages without a run. The call's end waits for the store to have them, so the
//! next message comes after them.

use std::collections::HashMap;

use conn_provider::realtime::{
    CallEnd, CallFailure, History, HistoryText, Sdp, Speaker, StartCallInput,
};
use tokio::sync::watch;

use super::{
    Arc, Inner, LiveThread, Mutex, Ordering, ProviderThread, ResumeThreadInput, RuntimePolicy,
    StartError, Value, from_json, is_subagent, json, lock, mpsc, native_thread_id, oneshot,
    start_next_queued, thread_load_key,
};
use crate::directory::ThreadDirectory;
use crate::store::{StoreResult, Tx};

/// How much of the conversation a call is offered: more than any provider takes.
const HISTORY_MESSAGES: usize = 128;
const HISTORY_BYTES: usize = 64 * 1024;
/// How long the end of a call waits for the store to take what was said.
pub(super) const STORE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// A client's request for a call.
#[derive(Clone, Debug)]
pub struct StartVoiceCall {
    /// The connection that owns the call. Only it can stop the call.
    pub owner: u64,
    /// The owner's name for the call, unique among its running calls.
    pub call_id: String,
    pub thread_id: String,
    pub offer: Sdp,
}

/// What the owner hears: at most one answer, then one end.
#[derive(Debug, PartialEq, Eq)]
pub enum VoiceCallEvent {
    Answer(Sdp),
    Ended(CallEnd),
}

/// Why a call did not start, or a stop was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceCallRefusal {
    /// The thread cannot take a call as it is; the text says why.
    Unsupported(&'static str),
    ThreadNotFound,
    Busy,
    NotOwner,
    TimedOut,
    Failed,
}

impl From<CallFailure> for VoiceCallRefusal {
    fn from(failure: CallFailure) -> Self {
        match failure {
            CallFailure::Unsupported => {
                Self::Unsupported("The installed Codex does not support voice calls.")
            }
            CallFailure::Busy => Self::Busy,
            CallFailure::TimedOut => Self::TimedOut,
            CallFailure::Stopped | CallFailure::Failed => Self::Failed,
        }
    }
}

/// The calls asked for and the threads that hold one. Bounded by the open request streams.
#[derive(Default)]
pub(crate) struct VoiceCalls(Mutex<Requests>);

#[derive(Default)]
struct Requests {
    /// Every request until its call ended, by owner and call id, so a stop also reaches a
    /// call that is not admitted yet.
    stops: HashMap<(u64, String), (String, watch::Sender<bool>)>,
    /// The owner of each thread's call.
    held: HashMap<String, u64>,
}

impl VoiceCalls {
    /// `None` while this owner runs a call of the same id.
    fn request(&self, input: &StartVoiceCall) -> Option<watch::Receiver<bool>> {
        use std::collections::hash_map::Entry;
        match lock(&self.0)
            .stops
            .entry((input.owner, input.call_id.clone()))
        {
            Entry::Occupied(_) => None,
            Entry::Vacant(slot) => {
                let (stop, stopped) = watch::channel(false);
                slot.insert((input.thread_id.clone(), stop));
                Some(stopped)
            }
        }
    }

    fn forget(&self, owner: u64, call_id: String) {
        lock(&self.0).stops.remove(&(owner, call_id));
    }

    /// Whether the thread is in a call. Decided on under the store lock.
    pub(crate) fn holds(&self, thread_id: &str) -> bool {
        lock(&self.0).held.contains_key(thread_id)
    }

    fn hold(&self, thread_id: &str, owner: u64) {
        lock(&self.0).held.insert(thread_id.to_owned(), owner);
    }

    fn release(&self, thread_id: &str) {
        lock(&self.0).held.remove(thread_id);
    }

    fn stop(&self, owner: u64, thread_id: &str, call_id: &str) -> Result<(), VoiceCallRefusal> {
        let requests = lock(&self.0);
        if requests.held.get(thread_id).is_some_and(|o| *o != owner) {
            return Err(VoiceCallRefusal::NotOwner);
        }
        if let Some((thread, stop)) = requests.stops.get(&(owner, call_id.to_owned()))
            && thread == thread_id
        {
            stop.send_replace(true);
        }
        Ok(())
    }
}

/// What a call needs from the store.
struct CallContext {
    thread: Value,
    provider_thread: Value,
    directory: ThreadDirectory,
    instance: String,
    /// The live session holds a scheduled run's side conversation, not the thread's own.
    leaves_side_conversation: bool,
}

/// The newest messages of the thread's own conversation, oldest first: what a person sees
/// there, back to the last fresh start. Also the last message of each side, however far back.
fn recent_history(tx: &Tx<'_>, tid: &str) -> StoreResult<Vec<HistoryText>> {
    let runs = tx.entities(tid, "runs")?;
    let fresh = runs.iter().any(|run| run["freshContext"] == true);
    let boundary = if fresh {
        let sent = tx.entities_where(tid, "turnItems", "type", "user_message")?;
        crate::fresh::boundary(&runs, &sent)
    } else {
        0
    };
    // The message of the fresh start. What lies before it, speech too, is another conversation.
    let first = runs
        .iter()
        .find(|run| boundary > 0 && run["ordinal"] == boundary)
        .and_then(|run| run["userMessageId"].as_str());
    let ordinals: HashMap<&str, (u64, bool)> = runs
        .iter()
        .filter_map(|run| {
            let ordinal = run["ordinal"].as_u64()?;
            Some((run["id"].as_str()?, (ordinal, run["freshContext"] == true)))
        })
        .collect();
    let visibility = crate::visibility::Visibility::new(&runs, &[]);
    let mut query = tx
        .sql()
        .prepare_cached(
            "SELECT body FROM entities INDEXED BY turn_items_in_order
             WHERE thread_id = ?1 AND kind = 'turnItems'
               AND json_extract(body, '$.type') IN ('user_message', 'assistant_message')
             ORDER BY ordinal DESC, id DESC",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = query.query([tid]).map_err(|e| e.to_string())?;
    let mut newest: Vec<HistoryText> = Vec::new();
    let mut bytes = 0;
    let mut at_start = false;
    while !at_start && let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let body: String = row.get(0).map_err(|e| e.to_string())?;
        let item: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
        if let Some((ordinal, fresh)) = item["runId"].as_str().and_then(|run| ordinals.get(run)) {
            if *ordinal < boundary {
                break;
            }
            // A schedule's side conversation.
            if *fresh && *ordinal > boundary {
                continue;
            }
        }
        at_start = first.is_some() && item["messageId"].as_str() == first;
        if !visibility.shows(&item) {
            continue;
        }
        let Some(said) = HistoryText::of(&item, tid) else {
            continue;
        };
        let full = newest.len() >= HISTORY_MESSAGES || bytes >= HISTORY_BYTES;
        let heard = |speaker| newest.iter().any(|said| said.speaker == speaker);
        if full && heard(Speaker::User) && heard(Speaker::Assistant) {
            break;
        }
        if !full || !heard(said.speaker) {
            bytes += said.text.len();
            newest.push(said);
        }
    }
    newest.reverse();
    Ok(newest)
}

type Admission = Result<CallContext, VoiceCallRefusal>;

/// The thread's session, ready for a call. It knows nothing of the call's offer.
struct Loaded {
    live: Arc<LiveThread>,
    provider_thread: ProviderThread,
    model_selection: conn_contract::ModelSelection,
    runtime_policy: RuntimePolicy,
}

/// Decides on a call and takes the thread for it. Runs under the store lock.
fn admit(tx: &Tx<'_>, calls: &VoiceCalls, owner: u64, tid: &str) -> Result<Admission, String> {
    use VoiceCallRefusal::{Busy, ThreadNotFound, Unsupported};
    let Some(thread) = tx
        .thread(tid)?
        .filter(|t| t["archivedAt"].is_null() && t["deletedAt"].is_null())
    else {
        return Ok(Err(ThreadNotFound));
    };
    let instance = thread["modelSelection"]["instanceId"]
        .as_str()
        .or_else(|| thread["providerInstanceId"].as_str())
        .unwrap_or_default()
        .to_owned();
    if tx.driver(&instance).as_deref() != Some("codex") {
        return Ok(Err(Unsupported("Voice calls need a Codex thread.")));
    }
    if !tx.provider_enabled(thread["projectId"].as_str(), &instance) {
        return Ok(Err(Unsupported("Codex is turned off for this project.")));
    }
    if calls.holds(tid)
        || crate::commands::active_run(tx, tid)?.is_some()
        || tx.session_effect_pending(tid)?
    {
        return Ok(Err(Busy));
    }
    let active = match thread["activeProviderThreadId"].as_str() {
        Some(id) => tx.entity(tid, "providerThreads", id)?,
        None => None,
    };
    let own = match active {
        Some(active) => Some(crate::fresh::conversation_thread(tx, tid, active)?),
        None => None,
    };
    // A restored conversation gets its history with the next message, on a new native thread.
    let Some(provider_thread) = own.filter(|pt| {
        pt["providerInstanceId"] == instance.as_str()
            && native_thread_id(pt).is_some()
            && pt["nativeMetadata"]["connRestoreKeptHistory"] != true
    }) else {
        return Ok(Err(Unsupported(
            "Send a message in this thread before you call.",
        )));
    };
    if provider_thread["goal"]["status"] == "active" {
        return Ok(Err(Busy));
    }
    let directory = crate::directory::resolve_with(&thread, |pid| {
        Ok::<_, String>(
            tx.project(pid)?
                .and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned)),
        )
    })??;
    calls.hold(tid, owner);
    Ok(Ok(CallContext {
        leaves_side_conversation: provider_thread["id"] != thread["activeProviderThreadId"],
        thread,
        provider_thread,
        directory,
        instance,
    }))
}

/// Whether the owner stopped the call or left.
fn given_up(
    stopped: &watch::Receiver<bool>,
    events: &mpsc::Sender<Result<VoiceCallEvent, VoiceCallRefusal>>,
) -> bool {
    *stopped.borrow() || events.is_closed()
}

/// Waits until [`given_up`].
async fn gives_up(
    mut stopped: watch::Receiver<bool>,
    events: &mpsc::Sender<Result<VoiceCallEvent, VoiceCallRefusal>>,
) {
    tokio::select! {
        _ = stopped.wait_for(|stopped| *stopped) => {}
        () = events.closed() => {}
    }
}

impl Inner {
    pub(crate) fn start_voice_call(
        self: &Arc<Self>,
        input: StartVoiceCall,
    ) -> crate::Subscription<VoiceCallEvent, VoiceCallRefusal> {
        // Room for all a call ever sends, so its end never waits for a slow client.
        let (events, received) = mpsc::channel(2);
        match self.voice_calls.request(&input) {
            Some(stopped) => {
                tokio::spawn(Arc::clone(self).run_voice_call(input, stopped, events));
            }
            None => {
                let _ = events.try_send(Err(VoiceCallRefusal::Busy));
            }
        }
        received
    }

    /// Asks the owner's call to end; its stream reports the end. A call that ended already is
    /// no error.
    pub(crate) fn stop_voice_call(
        &self,
        owner: u64,
        thread_id: &str,
        call_id: &str,
    ) -> Result<(), VoiceCallRefusal> {
        self.voice_calls.stop(owner, thread_id, call_id)
    }

    async fn run_voice_call(
        self: Arc<Self>,
        input: StartVoiceCall,
        stopped: watch::Receiver<bool>,
        events: mpsc::Sender<Result<VoiceCallEvent, VoiceCallRefusal>>,
    ) {
        let StartVoiceCall {
            owner,
            call_id,
            thread_id,
            offer,
        } = input;
        let end = self
            .admit_voice_call(owner, &thread_id, offer, &stopped, &events)
            .await;
        self.voice_calls.forget(owner, call_id);
        let _ = events.try_send(end.map(VoiceCallEvent::Ended));
    }

    /// The call from its admission to the release of the thread.
    async fn admit_voice_call(
        self: &Arc<Self>,
        owner: u64,
        thread_id: &str,
        offer: Sdp,
        stopped: &watch::Receiver<bool>,
        events: &mpsc::Sender<Result<VoiceCallEvent, VoiceCallRefusal>>,
    ) -> Result<CallEnd, VoiceCallRefusal> {
        if given_up(stopped, events) {
            return Ok(CallEnd::Stopped);
        }
        let (calls, tid) = (self.voice_calls.clone(), thread_id.to_owned());
        let admitting = self.db(move |store| {
            let tx = store.tx()?;
            let admitted = admit(&tx, &calls, owner, &tid);
            tx.rollback();
            admitted
        });
        tokio::pin!(admitting);
        let admitted = tokio::select! {
            biased;
            () = gives_up(stopped.clone(), events) => {
                drop(offer);
                // The store may take the thread for the call all the same.
                if matches!(admitting.await, Ok(Ok(_))) {
                    self.release_voice_call(thread_id).await;
                }
                return Ok(CallEnd::Stopped);
            }
            admitted = &mut admitting => admitted,
        };
        let context = admitted.unwrap_or(Err(VoiceCallRefusal::Failed))?;
        let end = self
            .hold_voice_call(thread_id, offer, context, stopped, events)
            .await;
        self.release_voice_call(thread_id).await;
        end
    }

    /// The call from the loaded thread to its end. The provider holds nothing of it afterwards.
    async fn hold_voice_call(
        self: &Arc<Self>,
        thread_id: &str,
        offer: Sdp,
        context: CallContext,
        stopped: &watch::Receiver<bool>,
        events: &mpsc::Sender<Result<VoiceCallEvent, VoiceCallRefusal>>,
    ) -> Result<CallEnd, VoiceCallRefusal> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let call = NEXT.fetch_add(1, Ordering::Relaxed);
        if given_up(stopped, events) {
            return Ok(CallEnd::Stopped);
        }
        let leaves = gives_up(stopped.clone(), events);
        tokio::pin!(leaves);
        let (done, loaded) = oneshot::channel();
        tokio::spawn(Arc::clone(self).load_for_call(thread_id.to_owned(), context, call, done));
        let loaded = tokio::select! {
            biased;
            () = &mut leaves => return Ok(CallEnd::Stopped),
            loaded = loaded => loaded,
        };
        let Loaded {
            live,
            provider_thread,
            model_selection,
            runtime_policy,
        } = loaded.ok().flatten().ok_or(VoiceCallRefusal::Failed)?;
        // Nothing waits between this and the first poll of the start.
        if given_up(stopped, events) {
            return Ok(CallEnd::Stopped);
        }
        let started = {
            let mut starting = live.session.start_call(StartCallInput {
                call,
                provider_thread,
                model_selection,
                runtime_policy,
                offer,
                history: self.call_history(thread_id),
            });
            tokio::select! {
                biased;
                // First, so the provider holds the call by the time a stop names it. It holds
                // it from the first poll on ([`Session::start_call`]).
                started = &mut starting => started?,
                () = &mut leaves => {
                    let _ = tokio::join!(live.session.stop_call(call), &mut starting);
                    return Ok(CallEnd::Stopped);
                }
            }
        };
        let _ = events.try_send(Ok(VoiceCallEvent::Answer(started.answer)));
        let end = tokio::select! {
            end = started.ended => end.unwrap_or(CallEnd::Lost),
            () = &mut leaves => {
                live.session.stop_call(call).await;
                CallEnd::Stopped
            }
        };
        let _ = tokio::time::timeout(STORE_TIMEOUT, self.events_stored(thread_id)).await;
        Ok(end)
    }

    /// What a call starts from, read once everything the session sent so far is stored.
    fn call_history(self: &Arc<Self>, thread_id: &str) -> History {
        let (inner, thread_id) = (Arc::downgrade(self), thread_id.to_owned());
        History::new(move || {
            let (inner, tid) = (inner.clone(), thread_id.clone());
            Box::pin(async move {
                let inner = inner.upgrade()?;
                tokio::time::timeout(STORE_TIMEOUT, inner.events_stored(&tid))
                    .await
                    .ok()?;
                let read = inner.db(move |store| {
                    let tx = store.tx()?;
                    let history = recent_history(&tx, &tid);
                    tx.rollback();
                    history
                });
                read.await
                    .inspect_err(|error| {
                        eprintln!("conn-engine: could not read a voice call's history: {error}");
                    })
                    .ok()
            })
        })
    }

    /// Waits until no given up call still opens or loads the thread's session.
    pub(crate) async fn session_loaded(&self, thread_id: &str) {
        drop(self.voice_loads.lock(thread_id).await);
    }

    /// [`Self::voice_session`] as its own task: once begun, it runs to its end even when the
    /// owner left, as a session opened halfway would leak. Until then, while another load runs,
    /// it goes away with its owner.
    async fn load_for_call(
        self: Arc<Self>,
        thread_id: String,
        context: CallContext,
        call: u64,
        mut done: oneshot::Sender<Option<Loaded>>,
    ) {
        let _loading = tokio::select! {
            biased;
            () = done.closed() => return,
            loading = self.voice_loads.lock(&thread_id) => loading,
        };
        // The owner may have left as the lock came.
        if done.is_closed() {
            return;
        }
        let mut loaded = self.voice_session(&thread_id, context, call).await.ok();
        // An archive or a delete closes the sessions it finds, and this one was not there yet.
        let tid = thread_id.clone();
        let gone = self
            .read(move |store| store.thread_record(&tid))
            .await
            .is_ok_and(|thread| {
                thread.is_none_or(|t| !t["archivedAt"].is_null() || !t["deletedAt"].is_null())
            });
        if gone {
            self.close_session(&thread_id).await;
            loaded = None;
        }
        if done.send(loaded).is_err() {
            // The call let go of the thread before this took the session for it.
            self.release_live(&thread_id);
        }
    }

    /// The thread's session with its own conversation loaded, as a turn start prepares it.
    async fn voice_session(
        self: &Arc<Self>,
        thread_id: &str,
        context: CallContext,
        call: u64,
    ) -> Result<Loaded, StartError> {
        let CallContext {
            thread,
            provider_thread,
            directory,
            instance,
            leaves_side_conversation,
        } = context;
        let model_selection: conn_contract::ModelSelection =
            from_json(thread["modelSelection"].clone()).map_err(|e| e.to_string())?;
        let mut runtime_policy: RuntimePolicy = from_json(json!({
            "runtimeMode": thread["runtimeMode"],
            "interactionMode": thread["interactionMode"],
            "cwd": directory.cwd(),
        }))
        .map_err(|e| e.to_string())?;
        if let Some(policy) = &self.policy_override {
            policy.apply(&mut runtime_policy);
        }
        runtime_policy.bind_task_review(thread_id);
        let moved = runtime_policy.cwd.as_deref() != directory.cwd();
        let _lease = match (&self.checkpoints, &runtime_policy.cwd) {
            (Some(locks), Some(cwd)) => Some(locks.workspace(cwd).await),
            _ => None,
        };
        let mut folder_identity = None;
        match directory {
            // An override never moves a bound thread out of its folder.
            ThreadDirectory::Folder(_) if moved => {
                return Err("The policy override names another folder."
                    .to_owned()
                    .into());
            }
            ThreadDirectory::Folder(folder) => {
                crate::directory::verify_folder_async(folder.clone()).await?;
                folder_identity = Some(crate::directory::folder_identity_async(folder).await);
            }
            ThreadDirectory::Worktree(worktree) if !moved => {
                self.ensure_worktree(worktree).await?;
            }
            _ => {}
        }
        if let Some(live) = self.live_thread(thread_id)
            && (live.instance != instance
                || live.subagent != is_subagent(&thread)
                || leaves_side_conversation
                || folder_identity.is_some_and(|now| now.is_none() || live.folder_identity != now))
        {
            self.close_session(thread_id).await;
        }
        let live = match self.hold_live_for_call(thread_id) {
            Some(live) => live,
            None => {
                self.open_live(
                    thread_id,
                    &instance,
                    &format!("provider-session:{thread_id}:call:{call}"),
                    &model_selection,
                    &runtime_policy,
                )
                .await?
                .ok_or(StartError::Abandoned)?;
                self.hold_live_for_call(thread_id)
                    .ok_or(StartError::Abandoned)?
            }
        };
        let known = lock(&live.state).provider_thread.clone();
        let stored: ProviderThread = match known {
            Some(known) => known,
            None => from_json(provider_thread).map_err(|e| e.to_string())?,
        };
        let load_key = |thread: &ProviderThread| {
            thread_load_key(
                live.session.as_ref(),
                thread,
                &model_selection,
                &runtime_policy,
            )
        };
        let loaded = if lock(&live.loaded_key).as_deref() == Some(load_key(&stored).as_str()) {
            stored
        } else {
            let resumed = live
                .session
                .resume_thread(ResumeThreadInput {
                    provider_thread: stored,
                    thread_id: Some(thread_id.into()),
                    model_selection: Some(model_selection.clone()),
                    runtime_policy: Some(runtime_policy.clone()),
                })
                .await
                .map_err(|e| self.provider_start_error(e))?;
            *lock(&live.loaded_key) = Some(load_key(&resumed));
            lock(&live.state).provider_thread = Some(resumed.clone());
            resumed
        };
        Ok(Loaded {
            live,
            provider_thread: loaded,
            model_selection,
            runtime_policy,
        })
    }

    /// The live session, kept from the idle reaper. Taken in one step with the lookup, as the
    /// reaper checks and removes a session in one step.
    fn hold_live_for_call(&self, thread_id: &str) -> Option<Arc<LiveThread>> {
        let sessions = lock(&self.live);
        let live = sessions.get(thread_id)?;
        lock(&live.state).voice_call = true;
        Some(Arc::clone(live))
    }

    /// Gives the session back to the idle reaper.
    fn release_live(&self, thread_id: &str) {
        if let Some(live) = self.live_thread(thread_id) {
            live.touch(self.clock.now_millis());
            lock(&live.state).voice_call = false;
        }
    }

    /// Frees the thread and starts what queued meanwhile.
    async fn release_voice_call(&self, thread_id: &str) {
        self.release_live(thread_id);
        let (calls, tid) = (self.voice_calls.clone(), thread_id.to_owned());
        let start_queued = !self.shutting_down();
        let released = self
            .db(move |store| -> Result<(), String> {
                // First, so the thread is free even when the store fails.
                calls.release(&tid);
                if !start_queued {
                    return Ok(());
                }
                let mut tx = store.tx()?;
                let started = start_next_queued(&mut tx, &tid, None)
                    .and_then(|next| tx.enqueue(None, next.as_slice()));
                match started {
                    Ok(()) => tx.commit(None).map(drop),
                    Err(error) => {
                        tx.rollback();
                        Err(error)
                    }
                }
            })
            .await;
        if let Err(error) = released {
            eprintln!("conn-engine: could not start queued work after a voice call: {error}");
        }
    }
}
