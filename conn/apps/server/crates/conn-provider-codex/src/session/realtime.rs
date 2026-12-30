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
//! What was said comes as `transcriptSegment` items (`thread/realtime/item/completed`), also
//! between a stop and its `closed`: speech that was still open then. They name their thread and
//! their own realtime session, so they pass by [`Lines`] to the thread's session, whatever the
//! call's state, and [`crate::mapper::Mapper`] stores each once. A call's end is told only
//! after them ([`caught_up`]). Codex itself keeps what no turn took for the next turn: at the
//! end it saves it to the native thread (`sessionInputSaved`, `sessionEnd`) without asking a
//! model. Conn neither sends that again nor shows it. The save comes before `closed`, so while
//! a thread owes one, no turn starts there ([`settled`]) and no next call reads the
//! conversation it starts from: both would miss the last words.

use std::{collections::HashMap, sync::Arc, time::Duration};

use conn_provider::realtime::{
    CallEnd, CallFailure, HistoryText, MAX_SDP_BYTES, Sdp, Speaker, StartCallInput, StartedCall,
};
use conn_provider_support::redact::conversation;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Inner, State, native_thread_id};
use crate::client::{AppServer, CallError, SessionMsg};
use crate::launch;

const START: &str = "thread/realtime/start";
const STOP: &str = "thread/realtime/stop";
const SDP: &str = "thread/realtime/sdp";
const ERROR: &str = "thread/realtime/error";
const CLOSED: &str = "thread/realtime/closed";
pub(crate) const ITEM_COMPLETED: &str = "thread/realtime/item/completed";

/// The most `initialItems` Codex takes for a call.
const SEED_ITEMS: usize = 128;
/// The most tokens they may hold in total, by Codex's own estimate ([`tokens`]). Past either
/// limit Codex refuses the call.
const SEED_TOKENS: usize = 8_192;

/// The calls on one app-server, by native thread. A thread with no call that owes nothing has
/// no entry.
#[derive(Default)]
pub(crate) struct Lines(HashMap<String, Line>);

#[derive(Default)]
struct Line {
    call: Option<Call>,
    /// The call whose stop still owes its `closed`.
    owes: Option<u64>,
    /// A start is on its way to the process; a stop goes out after it.
    writing: bool,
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
        self.0.get(native).is_some_and(|line| line.call.is_some())
    }

    /// Takes the thread for `call`. `false` when another call holds it.
    fn hold(&mut self, native: &str, call: Call) -> bool {
        let line = self.0.entry(native.to_owned()).or_default();
        if line.call.is_some() {
            return false;
        }
        line.call = Some(call);
        true
    }

    fn line(&mut self, id: u64) -> Option<(&String, &mut Line)> {
        self.0
            .iter_mut()
            .find(|(_, line)| line.call.as_ref().is_some_and(|call| call.id == id))
    }

    fn holds(&self, id: u64) -> bool {
        let mut calls = self.0.values().filter_map(|line| line.call.as_ref());
        calls.any(|call| call.id == id)
    }

    fn of_session(&self, session: &str) -> Option<u64> {
        let mut calls = self.0.values().filter_map(|line| line.call.as_ref());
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
        self.0
            .retain(|_, line| line.call.is_some() || line.owes.is_some() || line.writing);
    }

    /// Whether the thread owes the `closed` of an earlier call. Until that comes, Codex may
    /// still save what was said to the thread.
    pub(super) fn owes(&self, native: &str) -> bool {
        self.0
            .get(native)
            .is_some_and(|line| line.owes.is_some() || line.writing)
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
        true
    }

    fn written(&mut self, native: &str) {
        if let Some(line) = self.0.get_mut(native) {
            line.writing = false;
        }
        self.tidy();
    }

    /// The offer of the call `id` did not go out, so Codex hears no stop of it either.
    fn withdraw(&mut self, native: &str, id: u64) {
        let Some(line) = self.0.get_mut(native) else {
            return;
        };
        line.writing = false;
        if line.owes == Some(id) {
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
        line.owes = Some(id);
        Stop::First(native, generation, call.stop_timeout)
    }

    /// The stop of call `id` got its `closed`, or Codex holds nothing that it could end.
    fn settle(&mut self, native: &str, id: u64) {
        let Some(line) = self.0.get_mut(native) else {
            return;
        };
        if line.owes == Some(id) {
            line.owes = None;
        }
        self.end(id, CallEnd::Closed);
    }

    /// Reads one realtime notification. Returns the running call that an error broke: only a
    /// stop ends it. Transcripts, audio and items are not read here, and never logged.
    fn on_notification(&mut self, method: &str, params: &Value) -> Option<u64> {
        let native = params["threadId"].as_str()?;
        let line = self.0.get_mut(native)?;
        if let Some(owed) = line.owes {
            if method == CLOSED && params["reason"] == "requested" {
                self.settle(native, owed);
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
        if let Some(line) = self.0.get_mut(native) {
            line.owes = None;
            line.lose();
        }
        self.tidy();
    }

    /// The process is gone with its calls. One that has not sent its offer goes on.
    pub(crate) fn process_ended(&mut self) {
        for line in self.0.values_mut() {
            line.owes = None;
            line.writing = false;
            line.lose();
        }
        self.tidy();
    }
}

impl Line {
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
    };
    if !inner
        .server
        .update_realtime(|lines| lines.hold(&native, call))
    {
        return Err(CallFailure::Busy);
    }
    if let Some(app_thread) = input.provider_thread.app_thread_id.as_deref() {
        inner.lock().mapper.begin_call(&native, app_thread);
    }
    let ready = tokio::select! {
        biased;
        // Nothing answers a call that sent no offer: it was given up.
        given_up = &mut answer => Err(heard(given_up).err().unwrap_or(CallFailure::Failed)),
        ready = ready(inner, &native, &input) => ready,
    };
    let negotiated = match ready {
        Ok((generation, seed)) => tokio::time::timeout(
            inner.call_setup_timeout,
            negotiate(inner, &native, generation, &input, seed, answer),
        )
        .await
        .unwrap_or(Err(CallFailure::TimedOut)),
        Err(failure) => Err(failure),
    };
    match negotiated {
        Ok(answer) => Ok(StartedCall {
            answer,
            ended: after_speech(inner, ended),
        }),
        Err(failure) => {
            // Codex may hold the call all the same, after an error or without an answer.
            stop(&inner.server, input.call, CallEnd::Failed).await;
            Err(failure)
        }
    }
}

/// Waits until the thread is loaded and owes nothing for an earlier call. Returns the process
/// it is loaded on, and the `initialItems` from what the thread holds then.
async fn ready(
    inner: &Arc<Inner>,
    native: &str,
    input: &StartCallInput,
) -> Result<(u64, Vec<Value>), CallFailure> {
    let server = &inner.server;
    for _ in 0..LOADS {
        let generation = load(inner, input).await?;
        if !settled(inner, native).await {
            return Err(CallFailure::TimedOut);
        }
        let history = input.history.read().await.ok_or(CallFailure::Failed)?;
        if server.generation() == Some(generation) && server.is_loaded(native) {
            return Ok((generation, initial_items(&history)));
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

/// Waits until the thread owes nothing for an earlier call and what was said in it has been
/// sent on. `false` when that takes too long.
pub(super) async fn settled(inner: &Inner, native: &str) -> bool {
    let settled = until(&inner.server, |lines| !lines.owes(native));
    tokio::time::timeout(inner.call_setup_timeout, settled)
        .await
        .is_ok()
        && caught_up(inner).await
}

/// Loads the call's thread and checks that no text runs there.
async fn load(inner: &Arc<Inner>, input: &StartCallInput) -> Result<u64, CallFailure> {
    let model = launch::ThreadModel::of(&inner.listing(), &input.model_selection);
    let native = inner
        .loaded_thread(Some(&input.runtime_policy), &model)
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
    seed: Vec<Value>,
    mut answer: Answer,
) -> Result<Sdp, CallFailure> {
    let server = &inner.server;
    if !server.update_realtime(|lines| lines.offer(input.call, generation)) {
        return heard(answer.await);
    }
    let params = json!({
        "threadId": native,
        "version": "v3",
        "outputModality": "audio",
        "transport": {"type": "webrtc", "sdp": input.offer.expose()},
        "initialItems": seed,
    });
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

/// Codex's estimate of a text's tokens.
fn tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// `initialItems`: the conversation that a call starts from, oldest first, within
/// [`SEED_ITEMS`] and [`SEED_TOKENS`]. The last message of each side is always there, shortened
/// if it must be; then come the newest others, up to the first that does not fit. Codex gives
/// them to the realtime model only, and keeps them out of the thread's history.
fn initial_items(history: &[HistoryText]) -> Vec<Value> {
    let texts: Vec<(Speaker, String)> = history
        .iter()
        .map(|said| (said.speaker, conversation(&said.text)))
        .filter(|(_, text)| !text.is_empty())
        .collect();
    let last = |speaker| texts.iter().rposition(|(by, _)| *by == speaker);
    let size = |at: Option<usize>| at.and_then(|at| texts.get(at)).map_or(0, |t| tokens(&t.1));
    let (user, assistant) = (last(Speaker::User), last(Speaker::Assistant));
    let mut chosen = std::collections::BTreeMap::new();
    let mut left = SEED_TOKENS;
    // Each may take what the other leaves, and at least half.
    for (at, other) in [(user, assistant), (assistant, user)] {
        let Some((at, (_, text))) = at.and_then(|at| Some((at, texts.get(at)?))) else {
            continue;
        };
        let room = SEED_TOKENS.saturating_sub(size(other)).max(SEED_TOKENS / 2);
        let text = shortened(text, room);
        left = left.saturating_sub(tokens(&text));
        chosen.insert(at, text);
    }
    for (at, (_, text)) in texts.iter().enumerate().rev() {
        if chosen.contains_key(&at) {
            continue;
        }
        let Some(rest) = left.checked_sub(tokens(text)) else {
            break;
        };
        if chosen.len() == SEED_ITEMS {
            break;
        }
        left = rest;
        chosen.insert(at, text.clone());
    }
    chosen
        .into_iter()
        .filter_map(|(at, text)| {
            let role = match texts.get(at)?.0 {
                Speaker::User => "user",
                Speaker::Assistant => "assistant",
            };
            Some(json!({"role": role, "text": text}))
        })
        .collect()
}

/// `text` in at most `room` tokens: its start and its end, when it is longer.
fn shortened(text: &str, room: usize) -> String {
    const GAP: &str = "\n[…]\n";
    if tokens(text) <= room {
        return text.to_owned();
    }
    let half = (room * 4).saturating_sub(GAP.len()) / 2;
    let start = text.floor_char_boundary(half);
    let end = text.ceil_char_boundary(text.len().saturating_sub(half));
    let (start, end) = (text.get(..start), text.get(end..));
    [start.unwrap_or_default(), GAP, end.unwrap_or_default()].concat()
}

/// Whether a realtime notification says what was said. Everything else about a transcript,
/// such as `transcript/done`, repeats it or wraps it for the model.
pub(crate) fn is_segment(method: &str, params: &Value) -> bool {
    method == ITEM_COMPLETED && params["item"]["type"] == "transcriptSegment"
}

/// Waits until the session has sent the events of every frame that came so far. `false` when
/// it is gone or takes too long.
pub(super) async fn caught_up(inner: &Inner) -> bool {
    let (done, passed) = oneshot::channel();
    inner
        .server
        .deliver(&inner.inbox, SessionMsg::CaughtUp(done));
    // A session that is gone drops the sender.
    matches!(
        tokio::time::timeout(inner.call_stop_timeout, passed).await,
        Ok(Ok(()))
    )
}

/// The call's end, once what was said before it is on its way to the thread.
fn after_speech(
    inner: &Arc<Inner>,
    ended: oneshot::Receiver<CallEnd>,
) -> oneshot::Receiver<CallEnd> {
    let (tell, told) = oneshot::channel();
    let inner = Arc::downgrade(inner);
    tokio::spawn(async move {
        let end = ended.await.unwrap_or(CallEnd::Lost);
        if let Some(inner) = inner.upgrade() {
            caught_up(&inner).await;
        }
        let _ = tell.send(end);
    });
    told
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
        // The thread still owes the `closed`, which the next call waits for.
        server.update_realtime(|lines| lines.end(id, end));
    }
}

/// Gets one stop of the call `id` through to its process. One that Codex took is not sent
/// again, as each gives a `closed` of its own.
async fn write_stop(server: Arc<AppServer>, native: String, generation: u64, id: u64) {
    let mut pause = STOP_RETRY;
    loop {
        let owed = |lines: &Lines| lines.0.get(&native).is_some_and(|l| l.owes == Some(id));
        until(&server, |lines| {
            !owed(lines) || !lines.0.get(&native).is_some_and(|line| line.writing)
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

/// The session closes: its call ends, and what was said is passed on, before the thread is
/// let go.
pub(super) async fn close(inner: &Inner) {
    let server = &inner.server;
    if let Some(id) = server.read_realtime(|lines| lines.of_session(&inner.id)) {
        stop(server, id, CallEnd::Lost).await;
        caught_up(inner).await;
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
