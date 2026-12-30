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
//! and for any session on the process, so [`Lines`] is part of the router's state
//! ([`AppServer::update_realtime`]) and reads frames in the order they arrive.

use std::{collections::HashMap, sync::Arc, time::Duration};

use conn_provider::realtime::{
    CallEnd, CallFailure, MAX_SDP_BYTES, Sdp, StartCallInput, StartedCall,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Inner, State, native_thread_id};
use crate::client::{AppServer, CallError};
use crate::launch;

const START: &str = "thread/realtime/start";
const STOP: &str = "thread/realtime/stop";
const SDP: &str = "thread/realtime/sdp";
const ERROR: &str = "thread/realtime/error";
const CLOSED: &str = "thread/realtime/closed";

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
    /// The start went out, or is about to. Before that Codex knows nothing of the call.
    offered: bool,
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
    /// Write the one stop.
    First(String, Duration),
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

    /// Whether the thread owes the `closed` of an earlier call.
    fn owes(&self, native: &str) -> bool {
        self.0
            .get(native)
            .is_some_and(|line| line.owes.is_some() || line.writing)
    }

    /// The call `id` may send its offer now. `false`: it was given up.
    fn offer(&mut self, id: u64) -> bool {
        let Some((_, line)) = self.line(id) else {
            return false;
        };
        line.writing = true;
        if let Some(call) = &mut line.call {
            call.offered = true;
        }
        true
    }

    fn written(&mut self, native: &str) {
        if let Some(line) = self.0.get_mut(native) {
            line.writing = false;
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
        if !call.offered {
            self.end(id, end);
            return Stop::Done;
        }
        if call.stopping.is_some() {
            return Stop::Joined(call.stop_timeout);
        }
        call.stopping = Some(end);
        if let Some(answer) = call.answer.take() {
            let _ = answer.send(Err(failure_of(end)));
        }
        line.owes = Some(id);
        Stop::First(native, call.stop_timeout)
    }

    /// The stop of call `id` got its `closed`, or Codex refused it and sends none.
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
    /// stop ends it. Transcripts, audio and items are not read, kept or logged.
    fn on_notification(&mut self, method: &str, params: &Value) -> Option<u64> {
        let native = params["threadId"].as_str()?;
        let line = self.0.get_mut(native)?;
        if let Some(owed) = line.owes {
            if method == CLOSED && params["reason"] == "requested" {
                self.settle(native, owed);
            }
            return None;
        }
        let call = line.call.as_mut().filter(|call| call.offered)?;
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
        if let Some(call) = self.call.take_if(|call| call.offered) {
            call.finish(CallEnd::Lost);
        }
    }
}

/// Codex's own words stay here: they may quote SDP or a private URL.
fn refusal(error: &CallError) -> CallFailure {
    match error {
        CallError::Rpc(rpc)
            if rpc.code == -32601
                || rpc.message.starts_with("Invalid request: unknown variant")
                || rpc.message.contains("does not support realtime") =>
        {
            CallFailure::Unsupported
        }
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
        offered: false,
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
    let loaded = tokio::select! {
        biased;
        // Nothing answers a call that sent no offer: it was given up.
        given_up = &mut answer => heard(given_up).map(drop),
        loaded = load(inner, &input) => loaded,
    };
    let negotiated = match loaded {
        Ok(()) => tokio::time::timeout(
            inner.call_setup_timeout,
            negotiate(inner, &native, &input, answer),
        )
        .await
        .unwrap_or(Err(CallFailure::TimedOut)),
        Err(failure) => Err(failure),
    };
    match negotiated {
        Ok(answer) => Ok(StartedCall { answer, ended }),
        Err(failure) => {
            // Codex may hold the call all the same, after an error or without an answer.
            stop(&inner.server, input.call, CallEnd::Failed).await;
            Err(failure)
        }
    }
}

/// Loads the call's thread and checks that no text runs there.
async fn load(inner: &Arc<Inner>, input: &StartCallInput) -> Result<(), CallFailure> {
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
    Ok(())
}

/// A turn, a goal that Codex may continue, or a turn start still settling.
fn runs_text(state: &State, native: &str) -> bool {
    state.mapper.thread_busy(native)
        || state.mapper.active_goal(native).is_some()
        || state.mapper.abandoned_start_open()
        || state.orphan_turns.contains_key(native)
}

/// Sends the offer, once the thread owes nothing for an earlier call, and waits for the answer.
async fn negotiate(
    inner: &Arc<Inner>,
    native: &str,
    input: &StartCallInput,
    mut answer: Answer,
) -> Result<Sdp, CallFailure> {
    let server = &inner.server;
    tokio::select! {
        biased;
        given_up = &mut answer => return heard(given_up),
        () = until(server, |lines| !lines.owes(native)) => {}
    }
    if !server.update_realtime(|lines| lines.offer(input.call)) {
        return heard(answer.await);
    }
    let params = json!({
        "threadId": native,
        "version": "v3",
        "outputModality": "audio",
        "transport": {"type": "webrtc", "sdp": input.offer.expose()},
    });
    let sent = {
        let _writing = Writing { server, native };
        server.send(START, params).await
    };
    let refused = |error: CallError| {
        // Codex answered no, or is gone: it holds no call that a stop could end.
        if !matches!(error, CallError::Timeout) {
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
    let reply = sent.map_err(refused)?;
    tokio::select! {
        answered = &mut answer => heard(answered),
        reply = reply.wait() => {
            reply.map_err(refused)?;
            heard(answer.await)
        }
    }
}

/// A start on its way to the process. Also one that is dropped, unsent, lets the stop go out.
struct Writing<'a> {
    server: &'a AppServer,
    native: &'a str,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.server
            .update_realtime(|lines| lines.written(self.native));
    }
}

/// Ends the call `id` as `end` and returns once its owner is free of it. A call that sent no
/// offer ends without a word to Codex. Repeats join the stop under way; an id that holds no
/// call changes nothing.
pub(super) async fn stop(server: &Arc<AppServer>, id: u64, end: CallEnd) {
    let timeout = match server.update_realtime(|lines| lines.stop(id, end)) {
        Stop::Done => return,
        Stop::Joined(timeout) => timeout,
        Stop::First(native, timeout) => {
            // On its own, as the answer may come after the owner stopped waiting for it.
            tokio::spawn(write_stop(Arc::clone(server), native, id));
            timeout
        }
    };
    let gone = until(server, |lines| !lines.holds(id));
    if tokio::time::timeout(timeout, gone).await.is_err() {
        // The thread still owes the `closed`, which the next call waits for.
        server.update_realtime(|lines| lines.end(id, end));
    }
}

async fn write_stop(server: Arc<AppServer>, native: String, id: u64) {
    until(&server, |lines| {
        !lines.0.get(&native).is_some_and(|line| line.writing)
    })
    .await;
    let stopped = match server.send(STOP, json!({"threadId": native})).await {
        Ok(reply) => reply.wait().await.map(drop),
        Err(error) => Err(error),
    };
    // Without an answer the stop may still be on its way, and so may its `closed`.
    if matches!(stopped, Err(CallError::Rpc(_) | CallError::Stopped)) {
        server.update_realtime(|lines| lines.settle(&native, id));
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

/// The session closes: its call ends before the thread is let go.
pub(super) async fn close(server: &Arc<AppServer>, session: &str) {
    if let Some(id) = server.read_realtime(|lines| lines.of_session(session)) {
        stop(server, id, CallEnd::Lost).await;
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
/// How long a stop waits for Codex to confirm it.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(5);
