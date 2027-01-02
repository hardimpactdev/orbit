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
//! A call starts from the thread's recent visible text ([`recent_messages`]), which is sent and not
//! stored again. What is said in it becomes messages without a run
//! ([`Inner::store_speech`]). They are stored before the thread is free, so the next turn
//! comes after them. The provider's own conversation holds the same words by then.
//!
//! A slow provider completes the last words only after the call ended for its owner
//! ([`CallTail`]). The thread then settles: text is taken and queues, and a new call waits before
//! it reads the thread. Text waits no longer than the provider says
//! ([`CallTail::Overdue`]), a call no longer than [`TAIL_WAIT`].
//!
//! A run ends for everyone before the effect that started it has settled, and a rollback or a
//! close of the session may still be under way on a thread that shows no work. A call waits for
//! those too ([`Admission::EffectSettles`]): only work that goes on refuses it as busy.
//!
//! A spoken request can make the provider start a turn. It gets an ordinary run
//! ([`Inner::request_voice_turn`]), which starts at once, during the call too, and takes the turn that
//! already works. It outlives the hang-up. Until it shows, a queued message cannot be sent
//! ([`crate::commands::voice_turn_waits`]).

use std::collections::HashMap;

use conn_contract::{ConversationMessage, TurnItem, to_json};
use conn_provider::realtime::{
    CallEnd, CallFailure, CallMessage, CallRole, CallTail, Sdp, StartCallInput, StartedCall,
    turn_message_id,
};
use conn_provider::{EventRedactor, ProviderEvent};
use rusqlite::params;
use tokio::sync::watch;

use super::{
    Arc, Inner, LiveThread, Mutex, Ordering, ProviderThread, ResumeThreadInput, RuntimePolicy,
    StartError, Value, from_json, is_subagent, json, lock, mpsc, native_thread_id, oneshot,
    start_next_queued, thread_load_key,
};
use crate::directory::ThreadDirectory;
use crate::store::{Draft, Instance, StoreResult, Tx};

/// How many of the newest messages a call may start from, and about how many bytes of text. The
/// provider's own limits are not wider.
const RECENT_MESSAGES: usize = 128;
const RECENT_BYTES: usize = 128 * 1024;
/// How long a new call waits for the last words of the one before, and for the thread's session
/// effects to settle.
const TAIL_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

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
pub(crate) struct VoiceCalls {
    requests: Mutex<Requests>,
    /// Signalled when a thread has settled.
    settled: tokio::sync::Notify,
}

#[derive(Default)]
struct Requests {
    /// Every request until its call ended, by owner and call id, so a stop also reaches a
    /// call that is not admitted yet.
    stops: HashMap<(u64, String), (String, watch::Sender<bool>)>,
    /// The owner of each thread's call.
    held: HashMap<String, u64>,
    /// The threads whose call is over, but not all of it is stored; `true` once text no longer
    /// waits for that.
    settling: HashMap<String, bool>,
}

impl VoiceCalls {
    /// `None` while this owner runs a call of the same id.
    fn request(&self, input: &StartVoiceCall) -> Option<watch::Receiver<bool>> {
        use std::collections::hash_map::Entry;
        match lock(&self.requests)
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
        lock(&self.requests).stops.remove(&(owner, call_id));
    }

    /// Whether the thread is in a call. Decided on under the store lock.
    pub(crate) fn holds(&self, thread_id: &str) -> bool {
        lock(&self.requests).held.contains_key(thread_id)
    }

    fn hold(&self, thread_id: &str, owner: u64) {
        lock(&self.requests)
            .held
            .insert(thread_id.to_owned(), owner);
    }

    /// Whether a turn has to wait for the thread's call, or for what is left of it. Decided on
    /// under the store lock.
    pub(crate) fn withholds(&self, thread_id: &str) -> bool {
        let requests = lock(&self.requests);
        requests.held.contains_key(thread_id) || requests.settling.get(thread_id) == Some(&false)
    }

    fn settles(&self, thread_id: &str) -> bool {
        lock(&self.requests).settling.contains_key(thread_id)
    }

    /// Whether the provider may still start a turn for the thread's call. Decided on under the
    /// store lock.
    pub(crate) fn may_start_turns(&self, thread_id: &str) -> bool {
        self.holds(thread_id) || self.settles(thread_id)
    }

    /// Waits until nothing is left of the thread's last call.
    async fn settled(&self, thread_id: &str) {
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if !self.settles(thread_id) {
                return;
            }
            settled.await;
        }
    }

    /// The call is over for its owner, and the thread waits for the rest of it.
    fn settle(&self, thread_id: &str) {
        let mut requests = lock(&self.requests);
        requests.held.remove(thread_id);
        requests.settling.insert(thread_id.to_owned(), false);
    }

    /// Lets text go on. With `closed`, nothing is left of the call either.
    fn release(&self, thread_id: &str, closed: bool) {
        let mut requests = lock(&self.requests);
        requests.held.remove(thread_id);
        if closed {
            requests.settling.remove(thread_id);
            self.settled.notify_waiters();
        } else if let Some(overdue) = requests.settling.get_mut(thread_id) {
            *overdue = true;
        }
    }

    fn stop(&self, owner: u64, thread_id: &str, call_id: &str) -> Result<(), VoiceCallRefusal> {
        let requests = lock(&self.requests);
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
    history: Vec<CallMessage>,
}

/// What the store says to a call that it does not refuse.
enum Admission {
    /// The thread is the call's now.
    Taken(Box<CallContext>),
    /// The thread settles after its last call.
    CallSettles,
    /// No work goes on, but an effect on the thread's session has yet to settle
    /// ([`Tx::session_effect_pending`]).
    EffectSettles,
    /// The owner gave up while the call waited for the store. It takes nothing.
    GivenUp,
}

/// What a call left to come: the session it comes from, and when it is all there.
struct Rest {
    live: Arc<LiveThread>,
    tail: watch::Receiver<CallTail>,
}

/// The thread's session, ready for a call. It knows nothing of the call's offer.
struct Loaded {
    live: Arc<LiveThread>,
    provider_thread: ProviderThread,
    model_selection: conn_contract::ModelSelection,
    runtime_policy: RuntimePolicy,
}

/// The visible text of a turn item that a person or the provider wrote in this thread. What
/// agents, other threads and the server send as a user message is an instruction, not something
/// the person said.
fn call_message(item: &Value) -> Option<CallMessage> {
    let role = match item["type"].as_str()? {
        "user_message" => {
            let sent = ["senderThreadId", "linkedSender", "idleCompaction"];
            if item["createdBy"] != "user" || sent.iter().any(|key| !item[*key].is_null()) {
                return None;
            }
            CallRole::User
        }
        "assistant_message" => CallRole::Assistant,
        _ => return None,
    };
    let text = item["text"]
        .as_str()
        .filter(|text| !text.trim().is_empty())?;
    Some(CallMessage {
        role,
        text: text.to_owned(),
    })
}

/// The newest visible messages of the thread's current conversation, oldest first: what it shows
/// since its last fresh start, without what a fork inherited. The last message of each side is
/// always among them.
pub(crate) fn recent_messages(tx: &Tx<'_>, tid: &str) -> StoreResult<Vec<CallMessage>> {
    let runs = tx.entities(tid, "runs")?;
    let mut from = i64::MIN;
    if runs.iter().any(|run| run["freshContext"] == true) {
        let sent = tx.entities_where(tid, "turnItems", "type", "user_message")?;
        let boundary = crate::fresh::boundary(&runs, &sent);
        let first = runs.iter().find(|run| run["ordinal"] == boundary);
        from = first
            .and_then(|run| sent.iter().find(|item| item["runId"] == run["id"]))
            .and_then(|item| item["ordinal"].as_i64())
            .unwrap_or(from);
    }
    let visible = crate::visibility::Visibility::new(&runs, &tx.entities(tid, "attempts")?);
    let mut newest_first = tx
        .sql()
        .prepare_cached(
            "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'turnItems' AND ordinal >= ?2
             AND json_extract(body, '$.type') IN ('user_message', 'assistant_message')
             ORDER BY ordinal DESC, id DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = newest_first
        .query_map(params![tid, from], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let (mut found, mut bytes) = (Vec::new(), 0);
    let (mut user, mut assistant) = (false, false);
    for row in rows {
        let full = found.len() >= RECENT_MESSAGES || bytes >= RECENT_BYTES;
        if full && user && assistant {
            break;
        }
        let item: Value =
            serde_json::from_str(&row.map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let Some(message) = call_message(&item).filter(|_| visible.shows(&item)) else {
            continue;
        };
        let seen = match message.role {
            CallRole::User => &mut user,
            CallRole::Assistant => &mut assistant,
        };
        if !full || !*seen {
            bytes += message.text.len();
            found.push(message);
        }
        *seen = true;
    }
    found.reverse();
    Ok(found)
}

/// `text` without the session's own credentials.
fn without_credentials(redactor: &mut EventRedactor, text: String) -> String {
    let event = redactor.event(ProviderEvent::CommandOutputDelta {
        thread_id: "".into(),
        item_id: "".into(),
        chunk: text,
    });
    let ProviderEvent::CommandOutputDelta { mut chunk, .. } = event else {
        return String::new();
    };
    chunk.push_str(&redactor.finish("", "").unwrap_or_default());
    chunk
}

/// Decides on a call and takes the thread for it. Runs under the store lock.
fn admit(
    tx: &Tx<'_>,
    calls: &VoiceCalls,
    owner: u64,
    tid: &str,
) -> Result<Result<Admission, VoiceCallRefusal>, String> {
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
    if calls.settles(tid) {
        return Ok(Ok(Admission::CallSettles));
    }
    if calls.holds(tid)
        || crate::commands::active_run(tx, tid)?.is_some()
        || crate::commands::voice_turn_waits(tx, tid)?
    {
        return Ok(Err(Busy));
    }
    if tx.session_effect_pending(tid)? {
        return Ok(Ok(Admission::EffectSettles));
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
    let history = recent_messages(tx, tid)?;
    calls.hold(tid, owner);
    Ok(Ok(Admission::Taken(Box::new(CallContext {
        history,
        leaves_side_conversation: provider_thread["id"] != thread["activeProviderThreadId"],
        thread,
        provider_thread,
        directory,
        instance,
    }))))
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
    /// Gives a run to a turn the provider started on its own for something said in a call. The
    /// message's id names the turn, so the same request makes no second run. It carries no
    /// words: what was said is in the thread as speech already, or will be.
    pub(super) async fn request_voice_turn(
        self: &Arc<Self>,
        thread_id: &str,
        live: &LiveThread,
        native_turn: String,
    ) {
        let message_id = turn_message_id(&native_turn);
        let command = json!({
            "type": "message.dispatch",
            "commandId": format!("provider-continuation:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "text": "Spoken request",
            "notification": {
                "source": {"kind": "system"},
                "outcome": "updated",
                "summary": "Spoken request",
            },
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": "provider",
        });
        if let Err(error) = self.dispatch_value(command).await {
            eprintln!("conn-engine: could not start a run for a voice turn: {error}");
            live.session.refuse_voice_turn(native_turn).await;
        }
    }

    /// A text's run owns the voice turn `native_turn` now. The run queued for that turn ends before
    /// it starts, so it shows nothing and holds nothing.
    pub(super) async fn drop_voice_run(&self, thread_id: &str, native_turn: String) {
        let tid = thread_id.to_owned();
        let dropped = self
            .write(move |tx| {
                for run in crate::commands::queued_runs(tx, &tid)? {
                    if crate::commands::voice_turn(tx, &tid, &run)?.as_ref() == Some(&native_turn)
                        && let Some(id) = run["id"].as_str()
                    {
                        crate::commands::finish_run(tx, &tid, id, "cancelled", None)?;
                    }
                }
                Ok(())
            })
            .await;
        if let Err(error) = dropped {
            eprintln!("conn-engine: could not drop the run of a voice turn: {error}");
        }
    }

    /// The start of `run_id` failed or was abandoned. If a voice turn waits for that run, the
    /// provider stops it: no other run takes it.
    pub(super) async fn refuse_voice_run(&self, thread_id: &str, run_id: &str) {
        let Some(live) = self.live_thread(thread_id) else {
            return;
        };
        let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
        let turn = self
            .db(move |store| -> Result<Option<String>, String> {
                let tx = store.tx()?;
                let turn = tx.entity(&tid, "runs", &rid).and_then(|run| match run {
                    Some(run) => crate::commands::voice_turn(&tx, &tid, &run),
                    None => Ok(None),
                });
                tx.rollback();
                turn
            })
            .await;
        match turn {
            Ok(Some(turn)) => live.session.refuse_voice_turn(turn).await,
            Ok(None) => {}
            Err(error) => eprintln!("conn-engine: could not read a voice turn's run: {error}"),
        }
    }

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
        let deadline = tokio::time::Instant::now() + TAIL_WAIT;
        let context = loop {
            let mut effect = std::pin::pin!(self.effect_settled.notified());
            let mut shutdown = std::pin::pin!(self.shutdown_wake.notified());
            // Listen before the store is read, so what comes right after the read is not missed.
            effect.as_mut().enable();
            shutdown.as_mut().enable();
            tokio::select! {
                biased;
                () = gives_up(stopped.clone(), events) => return Ok(CallEnd::Stopped),
                settled = tokio::time::timeout_at(deadline, self.voice_calls.settled(thread_id)) => {
                    settled.map_err(|_| VoiceCallRefusal::TimedOut)?;
                }
            }
            let (calls, tid) = (self.voice_calls.clone(), thread_id.to_owned());
            let (stop, owner_events) = (stopped.clone(), events.clone());
            let admitting = self.db(move |store| {
                // Holding the thread even for a moment would refuse the next call as busy.
                if given_up(&stop, &owner_events) {
                    return Ok(Ok(Admission::GivenUp));
                }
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
                    // The store may have taken the thread for the call just before.
                    if matches!(admitting.await, Ok(Ok(Admission::Taken(_)))) {
                        self.release_voice_call(thread_id, true).await;
                    }
                    return Ok(CallEnd::Stopped);
                }
                admitted = &mut admitting => admitted,
            };
            match admitted.unwrap_or(Err(VoiceCallRefusal::Failed))? {
                Admission::Taken(context) => break *context,
                Admission::CallSettles => {}
                Admission::GivenUp => return Ok(CallEnd::Stopped),
                // A shutdown leaves a start that it cut off unsettled for the next process.
                Admission::EffectSettles if self.shutting_down() => {
                    return Err(VoiceCallRefusal::Failed);
                }
                Admission::EffectSettles => tokio::select! {
                    biased;
                    () = gives_up(stopped.clone(), events) => return Ok(CallEnd::Stopped),
                    () = shutdown => return Err(VoiceCallRefusal::Failed),
                    settled = tokio::time::timeout_at(deadline, effect) => {
                        settled.map_err(|_| VoiceCallRefusal::TimedOut)?;
                    }
                },
            }
        };
        let end = self
            .hold_voice_call(thread_id, offer, context, stopped, events)
            .await;
        let (end, rest) = match end {
            Ok((end, rest)) => (Ok(end), rest),
            Err(refusal) => (Err(refusal), None),
        };
        match rest {
            Some(rest) => {
                self.voice_calls.settle(thread_id);
                tokio::spawn(Arc::clone(self).settle_voice_call(thread_id.to_owned(), rest));
            }
            None => self.release_voice_call(thread_id, true).await,
        }
        end
    }

    /// Frees a thread whose provider is slow to end the call: for text at the provider's limit at
    /// the latest, for the next call once all that was said is stored.
    async fn settle_voice_call(self: Arc<Self>, thread_id: String, rest: Rest) {
        let Rest { live, mut tail } = rest;
        // A dropped sender sends nothing more either.
        let overdue = tail.wait_for(|tail| *tail != CallTail::Open).await;
        if overdue.is_ok_and(|tail| *tail == CallTail::Overdue) {
            self.release_voice_call(&thread_id, false).await;
            let _ = tail.wait_for(|tail| *tail == CallTail::Closed).await;
        }
        self.stored(&live).await;
        self.release_voice_call(&thread_id, true).await;
    }

    /// The call from the loaded thread to its end, and what may still come of it. The provider
    /// holds nothing else of it afterwards.
    async fn hold_voice_call(
        self: &Arc<Self>,
        thread_id: &str,
        offer: Sdp,
        mut context: CallContext,
        stopped: &watch::Receiver<bool>,
        events: &mpsc::Sender<Result<VoiceCallEvent, VoiceCallRefusal>>,
    ) -> Result<(CallEnd, Option<Rest>), VoiceCallRefusal> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let call = NEXT.fetch_add(1, Ordering::Relaxed);
        if given_up(stopped, events) {
            return Ok((CallEnd::Stopped, None));
        }
        let leaves = gives_up(stopped.clone(), events);
        tokio::pin!(leaves);
        let mut history = std::mem::take(&mut context.history);
        let (done, loaded) = oneshot::channel();
        tokio::spawn(Arc::clone(self).load_for_call(thread_id.to_owned(), context, call, done));
        let loaded = tokio::select! {
            biased;
            () = &mut leaves => return Ok((CallEnd::Stopped, None)),
            loaded = loaded => loaded,
        };
        let Loaded {
            live,
            provider_thread,
            model_selection,
            runtime_policy,
        } = loaded.ok().flatten().ok_or(VoiceCallRefusal::Failed)?;
        let servers = live.tools.as_ref().map_or(&[][..], |tools| &tools.servers);
        let mut redactor = EventRedactor::new(servers, &self.inherited_credentials);
        for message in &mut history {
            let text = std::mem::take(&mut message.text);
            message.text = without_credentials(&mut redactor, text);
        }
        // Nothing waits between this and the first poll of the start.
        if given_up(stopped, events) {
            return Ok((CallEnd::Stopped, None));
        }
        let started = {
            let mut starting = live.session.start_call(StartCallInput {
                call,
                provider_thread,
                model_selection,
                runtime_policy,
                offer,
                history,
            });
            tokio::select! {
                biased;
                // First, so the provider holds the call by the time a stop names it. It holds
                // it from the first poll on ([`Session::start_call`]).
                started = &mut starting => started?,
                () = &mut leaves => {
                    let _ = tokio::join!(live.session.stop_call(call), &mut starting);
                    return Ok((CallEnd::Stopped, None));
                }
            }
        };
        let StartedCall {
            answer,
            mut ended,
            tail,
        } = started;
        let _ = events.try_send(Ok(VoiceCallEvent::Answer(answer)));
        let end = tokio::select! {
            end = &mut ended => end.unwrap_or(CallEnd::Lost),
            () = &mut leaves => {
                live.session.stop_call(call).await;
                // The last words come before the end, unless the provider is slow.
                let _ = ended.await;
                CallEnd::Stopped
            }
        };
        let closed = *tail.borrow() == CallTail::Closed;
        self.stored(&live).await;
        Ok((end, (!closed).then_some(Rest { live, tail })))
    }

    /// Stores something said in a call, once: a repeat of what the thread has changes nothing.
    pub(super) async fn store_speech(
        &self,
        thread_id: &str,
        instance: &str,
        message: &ConversationMessage,
        turn_item: &TurnItem,
    ) {
        let (tid, instance) = (thread_id.to_owned(), instance.to_owned());
        let (message, item) = (to_json(message), to_json(turn_item));
        let written = self
            .write(move |tx| {
                let id = item["id"].as_str().unwrap_or_default();
                if tx.entity(&tid, "turnItems", id)?.is_some() {
                    return Ok(());
                }
                for (event, row) in [("message.updated", message), ("turn-item.updated", item)] {
                    let mut draft = Draft::new(&tid, event, row);
                    draft.provider_instance = Instance::Given(instance.clone());
                    tx.append(draft)?;
                }
                Ok(())
            })
            .await;
        if let Err(error) = written {
            eprintln!("conn-engine: could not store what was said in a voice call: {error}");
        }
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
            history: _,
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
                .resume_call_thread(ResumeThreadInput {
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
        {
            let mut state = lock(&live.state);
            state.voice_call = true;
            state.had_voice_call = true;
        }
        Some(Arc::clone(live))
    }

    /// Gives the session back to the idle reaper.
    fn release_live(&self, thread_id: &str) {
        if let Some(live) = self.live_thread(thread_id) {
            live.touch(self.clock.now_millis());
            lock(&live.state).voice_call = false;
        }
    }

    /// Frees the thread and starts what queued meanwhile. Without `closed`, the next call still
    /// waits.
    async fn release_voice_call(&self, thread_id: &str, closed: bool) {
        self.release_live(thread_id);
        let (calls, tid) = (self.voice_calls.clone(), thread_id.to_owned());
        let start_queued = !self.shutting_down();
        let released = self
            .db(move |store| -> Result<(), String> {
                // First, so the thread is free even when the store fails.
                calls.release(&tid, closed);
                if !start_queued {
                    return Ok(());
                }
                let mut tx = store.tx()?;
                let started = start_next_queued(&mut tx, &tid, None).and_then(|next| {
                    let mut effects: Vec<_> = next.into_iter().collect();
                    if closed {
                        effects.extend(crate::families::close_settled(&tx, &tid)?);
                    }
                    tx.enqueue(None, &effects)
                });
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
