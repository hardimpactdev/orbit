//! A voice call on the session's native thread, through the app-server's `thread/realtime/*`
//! methods. The client holds the WebRTC media; only the SDP offer and answer pass here.
//!
//! What Codex 0.180.0 does, and this relies on:
//! - `thread/realtime/start` answers `{}` at once. The SDP answer is a
//!   `thread/realtime/sdp` notification, before or after that reply.
//! - `thread/realtime/error` ends nothing by itself: no `closed` follows it until a stop.
//! - Every `thread/realtime/stop` gets one `thread/realtime/closed` with the reason
//!   `requested`, also when no call runs.
//!
//! Those notifications name the thread, not the call. The stop's own `closed` is therefore the
//! only border between two calls. A call gets exactly one stop, and from then on its thread
//! owes one `closed`: until that comes, every realtime frame on the thread is the old call's
//! and is dropped, and the next call's offer is not sent. This holds however late Codex is,
//! and for any session on the process. A stop that Codex fails to carry out leaves the call
//! running, so it is tried again until it holds. [`Lines`] is part of the router's
//! state ([`AppServer::update_realtime`]) and reads frames in the order they arrive. Offers and
//! stops are bound to the process that has the thread loaded.
//!
//! What was said is the exception ([`is_speech`]). Codex completes the last segments of a call
//! after its stop and before the `closed`, so they are read whenever they come, by the thread's
//! session. Codex itself keeps the same words for the next turn (`sessionInputSaved`), without a
//! turn or a model call. So the thread takes text again only once the old call is closed, or a
//! deadline passed ([`Owed::by`]), and a session that closes waits as long.
//! `flushTranscriptTailOnSessionEnd` stays off, as it may start a turn.

use std::{collections::HashMap, sync::Arc, time::Duration};

use conn_provider::realtime::{
    CallEnd, CallFailure, CallMessage, CallRole, CallTail, MAX_SDP_BYTES, Sdp, StartCallInput,
    StartedCall,
};
use conn_provider_support::redact::redact;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use super::{Inner, State, native_thread_id};
use crate::client::{AppServer, CallError, SessionMsg};
use crate::launch;

const START: &str = "thread/realtime/start";
const STOP: &str = "thread/realtime/stop";
const SDP: &str = "thread/realtime/sdp";
const ERROR: &str = "thread/realtime/error";
const CLOSED: &str = "thread/realtime/closed";
const ITEM_COMPLETED: &str = "thread/realtime/item/completed";

/// Codex's limits on `initialItems`: how many, and their estimated tokens in total. It refuses
/// a start over either.
const MAX_INITIAL_ITEMS: usize = 128;
const MAX_INITIAL_TOKENS: usize = 8_192;
/// An older message is not cut to fewer tokens than this.
const MIN_CUT_TOKENS: usize = 16;

/// Whether a notification is a finished segment of what was said.
pub(crate) fn is_speech(method: &str, params: &Value) -> bool {
    method == ITEM_COMPLETED && params["item"]["type"] == "transcriptSegment"
}

/// Codex's estimate: four bytes a token, rounded up for each item.
fn tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// `text` in at most `max` tokens, with `…` where it is cut.
fn cut(text: String, max: usize) -> String {
    const MARK: char = '…';
    if tokens(&text) <= max {
        return text;
    }
    let room = (max * 4).saturating_sub(MARK.len_utf8());
    let mut kept = 0;
    let mut out: String = text
        .chars()
        .take_while(|c| {
            kept += c.len_utf8();
            kept <= room
        })
        .collect();
    out.push(MARK);
    out
}

/// The call's `initialItems`: the newest messages that fit Codex's limits, oldest first, without
/// their secrets. The last message of each side is always there, cut if it must be. The first
/// older one that does not fit is cut, and nothing before it goes along.
fn initial_items(history: &[CallMessage]) -> Vec<Value> {
    struct Item {
        role: CallRole,
        text: String,
        kept: bool,
    }
    impl Item {
        /// Keeps the item in at most `max` tokens and returns what it takes.
        fn keep(&mut self, max: usize) -> usize {
            self.text = cut(std::mem::take(&mut self.text), max);
            self.kept = true;
            tokens(&self.text)
        }
    }
    let mut items: Vec<Item> = history
        .iter()
        .map(|message| Item {
            role: message.role,
            text: redact(&message.text),
            kept: false,
        })
        .filter(|item| !item.text.is_empty())
        .collect();
    let mut last: Vec<usize> = [CallRole::User, CallRole::Assistant]
        .into_iter()
        .filter_map(|role| items.iter().rposition(|item| item.role == role))
        .collect();
    // The shorter first: the longer gets all it leaves, and each at least half.
    last.sort_by_key(|at| items.get(*at).map(|item| tokens(&item.text)));
    let mut left = MAX_INITIAL_TOKENS;
    for (taken, at) in last.iter().enumerate() {
        if let Some(item) = items.get_mut(*at) {
            left -= item.keep(left / (last.len() - taken));
        }
    }
    let room = MAX_INITIAL_ITEMS - last.len();
    let older = items.iter_mut().rev().filter(|item| !item.kept);
    for item in older.take(room) {
        let fits = tokens(&item.text) <= left;
        if fits || left >= MIN_CUT_TOKENS {
            left -= item.keep(left);
        }
        if !fits {
            break;
        }
    }
    items
        .into_iter()
        .filter(|item| item.kept)
        .map(|item| json!({"role": item.role.as_str(), "text": item.text}))
        .collect()
}

/// The calls on one app-server, by native thread. A thread with no call that owes nothing has
/// no entry.
#[derive(Default)]
pub(crate) struct Lines {
    lines: HashMap<String, Line>,
    /// An offer went to the process, so what it writes from then on may quote a call.
    offered: bool,
}

#[derive(Default)]
struct Line {
    call: Option<Call>,
    /// The call whose stop still owes its `closed`.
    owes: Option<Owed>,
    /// A start is on its way to the process; a stop goes out after it.
    writing: bool,
}

#[derive(Clone, Copy)]
struct Owed {
    call: u64,
    /// Until when text and a closing session wait for it.
    by: Instant,
}

struct Call {
    id: u64,
    /// The session that holds it.
    session: String,
    /// The process its offer went to, or is about to. Before that Codex knows nothing of it.
    offered: Option<u64>,
    /// How the call ends, once its stop is under way.
    stopping: Option<CallEnd>,
    /// Taken by the first answer, or by what ends the call before one.
    answer: Option<oneshot::Sender<Result<Sdp, CallFailure>>>,
    ended: oneshot::Sender<CallEnd>,
    stop_timeout: Duration,
    tail_timeout: Duration,
}

impl Call {
    fn finish(self, end: CallEnd) {
        let end = self.stopping.unwrap_or(end);
        if let Some(answer) = self.answer {
            let _ = answer.send(Err(failure_of(end)));
        }
        let _ = self.ended.send(end);
    }
}

fn failure_of(end: CallEnd) -> CallFailure {
    match end {
        CallEnd::Stopped => CallFailure::Stopped,
        CallEnd::Closed | CallEnd::Failed | CallEnd::Lost => CallFailure::Failed,
    }
}

/// What a stop has to do.
enum Stop {
    /// Nothing is left of the call.
    Done,
    /// Write the one stop, to this thread on this process.
    First(String, u64, Duration),
    /// Another stop of the call is under way.
    Joined(Duration),
}

impl Lines {
    pub(crate) fn busy(&self, native: &str) -> bool {
        self.lines
            .get(native)
            .is_some_and(|line| line.call.is_some())
    }

    /// Takes the thread for `call`. `false` when another call holds it.
    fn hold(&mut self, native: &str, call: Call) -> bool {
        let line = self.lines.entry(native.to_owned()).or_default();
        if line.call.is_some() {
            return false;
        }
        line.call = Some(call);
        true
    }

    fn line(&mut self, id: u64) -> Option<(&String, &mut Line)> {
        self.lines
            .iter_mut()
            .find(|(_, line)| line.call.as_ref().is_some_and(|call| call.id == id))
    }

    fn holds(&self, id: u64) -> bool {
        let mut calls = self.lines.values().filter_map(|line| line.call.as_ref());
        calls.any(|call| call.id == id)
    }

    fn of_session(&self, session: &str) -> Option<u64> {
        let mut calls = self.lines.values().filter_map(|line| line.call.as_ref());
        calls.find(|call| call.session == session).map(|c| c.id)
    }

    fn end(&mut self, id: u64, end: CallEnd) {
        if let Some((_, line)) = self.line(id)
            && let Some(call) = line.call.take()
        {
            call.finish(end);
        }
        self.tidy();
    }

    fn tidy(&mut self) {
        self.lines
            .retain(|_, line| line.call.is_some() || line.owes.is_some() || line.writing);
    }

    /// Whether the thread owes the `closed` of an earlier call.
    fn owes(&self, native: &str) -> bool {
        self.lines
            .get(native)
            .is_some_and(|line| line.owes.is_some() || line.writing)
    }

    /// Until when to wait for the `closed` of an earlier call; `None` when nothing is owed.
    fn owed_until(&self, native: &str) -> Option<Instant> {
        self.lines.get(native)?.owes.map(|owed| owed.by)
    }

    /// Whether the thread owes the `closed` of the call `id`.
    fn owes_call(&self, native: &str, id: u64) -> bool {
        self.lines
            .get(native)
            .is_some_and(|line| line.owes_call(id))
    }

    /// The call `id` sends its offer to the process `generation` now. `false`: it was given up.
    fn offer(&mut self, id: u64, generation: u64) -> bool {
        let Some((_, line)) = self.line(id) else {
            return false;
        };
        line.writing = true;
        if let Some(call) = &mut line.call {
            call.offered = Some(generation);
        }
        self.offered = true;
        true
    }

    fn written(&mut self, native: &str) {
        if let Some(line) = self.lines.get_mut(native) {
            line.writing = false;
        }
        self.tidy();
    }

    /// The offer of the call `id` did not go out, so Codex hears no stop of it either.
    fn withdraw(&mut self, native: &str, id: u64) {
        let Some(line) = self.lines.get_mut(native) else {
            return;
        };
        line.writing = false;
        if line.owes_call(id) {
            self.settle(native, id);
        } else if let Some(call) = line.call.as_mut().filter(|call| call.id == id) {
            call.offered = None;
        }
        self.tidy();
    }

    fn stop(&mut self, id: u64, end: CallEnd) -> Stop {
        let Some((native, line)) = self.line(id) else {
            return Stop::Done;
        };
        let native = native.clone();
        let Some(call) = &mut line.call else {
            return Stop::Done;
        };
        let Some(generation) = call.offered else {
            self.end(id, end);
            return Stop::Done;
        };
        if call.stopping.is_some() {
            return Stop::Joined(call.stop_timeout);
        }
        call.stopping = Some(end);
        if let Some(answer) = call.answer.take() {
            let _ = answer.send(Err(failure_of(end)));
        }
        line.owes = Some(Owed {
            call: id,
            by: Instant::now() + call.stop_timeout + call.tail_timeout,
        });
        Stop::First(native, generation, call.stop_timeout)
    }

    /// The stop of call `id` got its `closed`, or Codex holds nothing that it could end.
    fn settle(&mut self, native: &str, id: u64) {
        let Some(line) = self.lines.get_mut(native) else {
            return;
        };
        if line.owes_call(id) {
            line.owes = None;
        }
        self.end(id, CallEnd::Closed);
    }

    /// Reads one realtime notification. Returns the running call that an error broke: only a
    /// stop ends it. Nothing of what the others carry is read, kept or logged.
    fn on_notification(&mut self, method: &str, params: &Value) -> Option<u64> {
        let native = params["threadId"].as_str()?;
        let line = self.lines.get_mut(native)?;
        if let Some(owed) = line.owes {
            if method == CLOSED && params["reason"] == "requested" {
                self.settle(native, owed.call);
            }
            return None;
        }
        let call = line.call.as_mut().filter(|call| call.offered.is_some())?;
        let id = call.id;
        match method {
            SDP => {
                let sdp = params["sdp"]
                    .as_str()
                    .filter(|sdp| !sdp.trim().is_empty() && sdp.len() <= MAX_SDP_BYTES)
                    .map(|sdp| Sdp::new(sdp.to_owned()));
                if let Some(answer) = call.answer.take() {
                    let _ = answer.send(sdp.ok_or(CallFailure::Failed));
                }
            }
            ERROR => match call.answer.take() {
                // The start waits for this, and stops the call.
                Some(answer) => drop(answer.send(Err(CallFailure::Failed))),
                None => return Some(id),
            },
            CLOSED => self.end(id, CallEnd::Closed),
            _ => {}
        }
        None
    }

    /// Codex unloaded the thread, after every frame it had for it.
    pub(crate) fn thread_closed(&mut self, native: &str) {
        if let Some(line) = self.lines.get_mut(native) {
            line.owes = None;
            line.lose();
        }
        self.tidy();
    }

    /// The process is gone with its calls. One that has not sent its offer goes on. Returns
    /// whether the process ever had an offer: then nothing it wrote may be shown.
    pub(crate) fn process_ended(&mut self) -> bool {
        for line in self.lines.values_mut() {
            line.owes = None;
            line.writing = false;
            line.lose();
        }
        self.tidy();
        std::mem::take(&mut self.offered)
    }
}

impl Line {
    fn owes_call(&self, id: u64) -> bool {
        self.owes.is_some_and(|owed| owed.call == id)
    }

    fn lose(&mut self) {
        if let Some(call) = self.call.take_if(|call| call.offered.is_some()) {
            call.finish(CallEnd::Lost);
        }
    }
}

/// Whether Codex has no realtime calls, or none on this thread.
fn no_realtime(error: &CallError) -> bool {
    matches!(error, CallError::Rpc(rpc) if rpc.code == -32601
        || rpc.message.starts_with("Invalid request: unknown variant")
        || rpc.message.contains("does not support realtime"))
}

/// Whether a refused start or stop shows that no call runs on the thread. Any other refusal
/// (`failed to stop realtime conversation: …`) says nothing about that.
fn holds_nothing(error: &CallError) -> bool {
    no_realtime(error)
        || matches!(error, CallError::Stopped)
        || matches!(error, CallError::Rpc(rpc) if rpc.message.starts_with("thread not found"))
}

/// Codex's own words stay here: they may quote SDP or a private URL.
fn refusal(error: &CallError) -> CallFailure {
    match error {
        error if no_realtime(error) => CallFailure::Unsupported,
        CallError::Timeout => CallFailure::TimedOut,
        _ => CallFailure::Failed,
    }
}

type Answer = oneshot::Receiver<Result<Sdp, CallFailure>>;

/// What the call's first answer, or its end before one, says.
fn heard(
    answer: Result<Result<Sdp, CallFailure>, oneshot::error::RecvError>,
) -> Result<Sdp, CallFailure> {
    answer.unwrap_or(Err(CallFailure::Failed))
}

pub(super) async fn start(
    inner: &Arc<Inner>,
    input: StartCallInput,
) -> Result<StartedCall, CallFailure> {
    let native = native_thread_id(&input.provider_thread).ok_or(CallFailure::Failed)?;
    {
        let mut state = inner.lock();
        if state.closed {
            return Err(CallFailure::Failed);
        }
        match &state.thread {
            Some((held, _)) if *held != native => return Err(CallFailure::Failed),
            Some(_) => {}
            None => {
                state.thread = Some((native.clone(), None));
                state.app_thread_id = conn_contract::to_json(&input.provider_thread)["appThreadId"]
                    .as_str()
                    .map(str::to_owned);
            }
        }
        // What is said names only the native thread.
        if state.mapper.root_thread(&native).is_none() {
            let row = conn_contract::to_json(&input.provider_thread);
            state.mapper.remember_root_thread(&native, row, false);
        }
        // Codex may start turns there from now on, until text comes after the call.
        state.mapper.begin_call(&native);
    }
    let (answer_tx, mut answer) = oneshot::channel();
    let (ended_tx, ended) = oneshot::channel();
    // Before anything waits, so a stop finds the call from here on.
    let call = Call {
        id: input.call,
        session: inner.id.clone(),
        offered: None,
        stopping: None,
        answer: Some(answer_tx),
        ended: ended_tx,
        stop_timeout: inner.call_stop_timeout,
        tail_timeout: inner.call_tail_timeout,
    };
    if !inner
        .server
        .update_realtime(|lines| lines.hold(&native, call))
    {
        return Err(CallFailure::Busy);
    }
    let ready = tokio::select! {
        biased;
        // Nothing answers a call that sent no offer: it was given up.
        given_up = &mut answer => Err(heard(given_up).err().unwrap_or(CallFailure::Failed)),
        ready = ready(inner, &native, &input) => ready,
    };
    let negotiated = match ready {
        Ok(generation) => tokio::time::timeout(
            inner.call_setup_timeout,
            negotiate(inner, &native, generation, &input, answer),
        )
        .await
        .unwrap_or(Err(CallFailure::TimedOut)),
        Err(failure) => Err(failure),
    };
    match negotiated {
        Ok(answer) => {
            let (told, heard) = oneshot::channel();
            let (tail, rest) = watch::channel(CallTail::Open);
            let (server, inbox) = (Arc::clone(&inner.server), inner.inbox.clone());
            tokio::spawn(async move {
                let end = ended.await.unwrap_or(CallEnd::Lost);
                let owed = |lines: &Lines| lines.owes_call(&native, input.call);
                let late = server.read_realtime(owed);
                drained(&server, &inbox).await;
                if !late {
                    tail.send_replace(CallTail::Closed);
                }
                let _ = told.send(end);
                if !late {
                    return;
                }
                if !settled(&server, &native).await {
                    tail.send_replace(CallTail::Overdue);
                    until(&server, |lines| !owed(lines)).await;
                }
                drained(&server, &inbox).await;
                tail.send_replace(CallTail::Closed);
            });
            Ok(StartedCall {
                answer,
                ended: heard,
                tail: rest,
            })
        }
        Err(failure) => {
            // Codex may hold the call all the same, after an error or without an answer.
            stop(&inner.server, input.call, CallEnd::Failed).await;
            Err(failure)
        }
    }
}

/// Waits until the thread is loaded and owes nothing for an earlier call. Returns the process
/// it is loaded on.
async fn ready(
    inner: &Arc<Inner>,
    native: &str,
    input: &StartCallInput,
) -> Result<u64, CallFailure> {
    let server = &inner.server;
    for _ in 0..LOADS {
        let generation = load(inner, input).await?;
        let settled = until(server, |lines| !lines.owes(native));
        tokio::time::timeout(inner.call_setup_timeout, settled)
            .await
            .map_err(|_| CallFailure::TimedOut)?;
        if server.generation() == Some(generation) && server.is_loaded(native) {
            apply_settings(inner, native, generation, input).await?;
            // The settings are the loaded thread's, so they are gone if it was unloaded since.
            if server.generation() == Some(generation) && server.is_loaded(native) {
                return Ok(generation);
            }
        }
        // Codex unloaded the thread meanwhile, or its process ended: the thread loads again.
        if let Some((held, loaded_on)) = &mut inner.lock().thread
            && held == native
        {
            *loaded_on = None;
        }
    }
    Err(CallFailure::Failed)
}

/// Gives the loaded thread what a `turn/start` of Conn's would: its folder, approvals, reviewer,
/// sandbox, model and interaction mode. Codex starts the turns of a call itself, with what the thread
/// holds. Codex answers `{}` also when it did not take a setting, so the loaded thread is asked what
/// is in force. One that does not hold these permissions gets no call.
async fn apply_settings(
    inner: &Arc<Inner>,
    native: &str,
    generation: u64,
    input: &StartCallInput,
) -> Result<(), CallFailure> {
    let settings = launch::thread_settings(
        native,
        &input.runtime_policy,
        &input.model_selection,
        &inner.listing(),
    );
    let wanted = settings.clone();
    let applied = async {
        let ask = async |method: &str, params: Value| {
            let reply = inner.server.send_on(generation, method, params).await?;
            reply.wait().await
        };
        ask("thread/settings/update", settings).await?;
        ask(
            "thread/resume",
            json!({"threadId": native, "excludeTurns": true}),
        )
        .await
    };
    match tokio::time::timeout(inner.call_setup_timeout, applied).await {
        Ok(Ok(held)) if holds_permissions(&held, &wanted) => Ok(()),
        Ok(Ok(_)) => Err(CallFailure::Failed),
        Ok(Err(error)) => Err(refusal(&error)),
        Err(_) => Err(CallFailure::TimedOut),
    }
}

/// Whether a loaded thread (`held`, a `thread/resume` answer) has the approvals, reviewer and sandbox
/// that `wanted` set. Codex adds the defaults of what was left out.
fn holds_permissions(held: &Value, wanted: &Value) -> bool {
    fn has(held: &Value, wanted: &Value) -> bool {
        match wanted {
            Value::Object(fields) => fields.iter().all(|(key, value)| has(&held[key], value)),
            other => held == other,
        }
    }
    [
        ("approvalPolicy", "approvalPolicy"),
        ("approvalsReviewer", "approvalsReviewer"),
        ("sandbox", "sandboxPolicy"),
    ]
    .iter()
    .all(|(held_as, set_as)| wanted[set_as].is_null() || has(&held[held_as], &wanted[set_as]))
}

/// Loads the call's thread and checks that no text runs there.
async fn load(inner: &Arc<Inner>, input: &StartCallInput) -> Result<u64, CallFailure> {
    let model = launch::ThreadModel::of(&inner.listing(), &input.model_selection);
    let permissions = launch::load_permissions(&input.runtime_policy);
    let native = inner
        .loaded_thread_with(Some(&input.runtime_policy), &model, Some(permissions))
        .await
        .map_err(|_| CallFailure::Failed)?;
    let state = inner.lock();
    if state.closed {
        return Err(CallFailure::Failed);
    }
    if runs_text(&state, &native) {
        return Err(CallFailure::Busy);
    }
    let loaded_on = state
        .thread
        .as_ref()
        .and_then(|(_, generation)| *generation);
    loaded_on.ok_or(CallFailure::Failed)
}

/// A turn, a goal that Codex may continue, or a turn start still settling.
fn runs_text(state: &State, native: &str) -> bool {
    state.mapper.thread_busy(native)
        || state.mapper.active_goal(native).is_some()
        || state.mapper.abandoned_start_open()
        || state.orphan_turns.contains_key(native)
}

/// Sends the offer and waits for the answer.
async fn negotiate(
    inner: &Arc<Inner>,
    native: &str,
    generation: u64,
    input: &StartCallInput,
    mut answer: Answer,
) -> Result<Sdp, CallFailure> {
    let server = &inner.server;
    if !server.update_realtime(|lines| lines.offer(input.call, generation)) {
        return heard(answer.await);
    }
    let mut params = json!({
        "threadId": native,
        "version": "v3",
        "outputModality": "audio",
        "transport": {"type": "webrtc", "sdp": input.offer.expose()},
    });
    let items = initial_items(&input.history);
    if !items.is_empty() {
        params["initialItems"] = json!(items);
    }
    let reply = {
        let mut writing = Writing {
            server,
            native,
            id: input.call,
            sent: false,
        };
        // An offer that still waits for room is taken back.
        let sent = tokio::select! {
            biased;
            given_up = &mut answer => return heard(given_up),
            sent = server.send_on(generation, START, params) => sent,
        };
        writing.sent = sent.is_ok();
        sent.map_err(|error| refusal(&error))?
    };
    let refused = |error: CallError| {
        if holds_nothing(&error) {
            server.update_realtime(|lines| {
                if lines
                    .line(input.call)
                    .is_some_and(|(_, l)| l.owes.is_none())
                {
                    lines.end(input.call, CallEnd::Failed);
                }
            });
        }
        refusal(&error)
    };
    tokio::select! {
        answered = &mut answer => heard(answered),
        reply = reply.wait() => {
            reply.map_err(refused)?;
            heard(answer.await)
        }
    }
}

/// A start on its way to the process. Dropped unsent, it takes the offer back.
struct Writing<'a> {
    server: &'a AppServer,
    native: &'a str,
    id: u64,
    sent: bool,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.server.update_realtime(|lines| {
            if self.sent {
                lines.written(self.native);
            } else {
                lines.withdraw(self.native, self.id);
            }
        });
    }
}

/// Ends the call `id` as `end` and returns once its owner is free of it. A call that sent no
/// offer ends without a word to Codex. Repeats join the stop under way; an id that holds no
/// call changes nothing.
pub(super) async fn stop(server: &Arc<AppServer>, id: u64, end: CallEnd) {
    let timeout = match server.update_realtime(|lines| lines.stop(id, end)) {
        Stop::Done => return,
        Stop::Joined(timeout) => timeout,
        Stop::First(native, generation, timeout) => {
            // On its own, as it may take longer than its owner waits for it.
            tokio::spawn(write_stop(Arc::clone(server), native, generation, id));
            timeout
        }
    };
    let gone = until(server, |lines| !lines.holds(id));
    if tokio::time::timeout(timeout, gone).await.is_err() {
        // The thread still owes the `closed`, which its next text and call wait for.
        server.update_realtime(|lines| lines.end(id, end));
    }
}

/// Gets one stop of the call `id` through to its process. One that Codex took is not sent
/// again, as each gives a `closed` of its own.
async fn write_stop(server: Arc<AppServer>, native: String, generation: u64, id: u64) {
    let mut pause = STOP_RETRY;
    loop {
        let owed = |lines: &Lines| lines.owes_call(&native, id);
        until(&server, |lines| {
            !owed(lines) || !lines.lines.get(&native).is_some_and(|line| line.writing)
        })
        .await;
        if !server.read_realtime(owed) {
            return;
        }
        let params = json!({"threadId": native});
        let error = match server.send_on(generation, STOP, params).await {
            Ok(reply) => match reply.wait().await {
                // Its `closed` is on the way, or may be.
                Ok(_) | Err(CallError::Timeout) => return,
                Err(error) => error,
            },
            Err(error) => error,
        };
        if holds_nothing(&error) {
            server.update_realtime(|lines| lines.settle(&native, id));
            return;
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(STOP_TIMEOUT);
    }
}

/// Waits until `ready` holds for the calls.
async fn until(server: &AppServer, ready: impl Fn(&Lines) -> bool) {
    loop {
        let changed = server.realtime_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if server.read_realtime(&ready) {
            return;
        }
        changed.await;
    }
}

/// Reads one realtime notification, in the router.
pub(crate) fn on_notification(server: &Arc<AppServer>, method: &str, params: &Value) {
    let broken = server.update_realtime(|lines| lines.on_notification(method, params));
    if let Some(id) = broken {
        let server = Arc::clone(server);
        tokio::spawn(async move { stop(&server, id, CallEnd::Failed).await });
    }
}

/// Waits until the thread owes nothing for an earlier call. `false`: Codex took too long.
pub(super) async fn settled(server: &AppServer, native: &str) -> bool {
    let Some(by) = server.read_realtime(|lines| lines.owed_until(native)) else {
        return true;
    };
    let closed = until(server, |lines| lines.owed_until(native).is_none());
    tokio::time::timeout_at(by, closed).await.is_ok()
}

/// Waits until the session has sent every event for the frames that came so far.
pub(super) async fn drained(server: &Arc<AppServer>, inbox: &mpsc::Sender<SessionMsg>) {
    let (done, drained) = oneshot::channel();
    server.deliver(inbox, SessionMsg::Drained(done));
    // Dropped unanswered when the session is gone or could not keep up.
    let _ = drained.await;
}

/// The session closes: its call ends before the thread is let go, and what was said in it, or in
/// one that Codex is still slow to close, is sent.
pub(super) async fn close(inner: &Arc<Inner>, native: Option<&str>) {
    let server = &inner.server;
    let call = server.read_realtime(|lines| lines.of_session(&inner.id));
    if let Some(id) = call {
        stop(server, id, CallEnd::Lost).await;
    }
    let late = native.filter(|native| server.read_realtime(|lines| lines.owes(native)));
    if let Some(native) = late {
        settled(server, native).await;
    }
    if call.is_some() || late.is_some() {
        drained(server, &inner.inbox).await;
    }
}

/// [`close`] without waiting for it.
pub(super) fn interrupt(server: &Arc<AppServer>, session: &str) {
    if let Some(id) = server.read_realtime(|lines| lines.of_session(session))
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        let server = Arc::clone(server);
        runtime.spawn(async move { stop(&server, id, CallEnd::Lost).await });
    }
}

/// How long a call may take from its start to its SDP answer.
pub(crate) const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a call loads its thread before it gives up.
const LOADS: usize = 3;
/// The first wait before a stop that Codex refused is sent again.
const STOP_RETRY: Duration = Duration::from_millis(250);
/// How long a stop waits for Codex to confirm it.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How much longer the thread waits for what such a call still owes, before text goes on without
/// it or the session closes. A server that stops waits as long, at most.
pub(crate) const TAIL_TIMEOUT: Duration = Duration::from_secs(15);
