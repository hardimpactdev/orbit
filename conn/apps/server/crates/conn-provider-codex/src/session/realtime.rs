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
//! Those notifications name only the thread. So a call gets exactly one stop, and the session
//! keeps it until that stop's own `closed` came: a late frame then finds no later call.

use std::{sync::Arc, time::Duration};

use conn_provider::realtime::{
    CallEnd, CallFailure, MAX_SDP_BYTES, Sdp, StartCallInput, StartedCall,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Inner, State, native_thread_id};
use crate::client::CallError;
use crate::launch;

const START: &str = "thread/realtime/start";
const STOP: &str = "thread/realtime/stop";
const STARTED: &str = "thread/realtime/started";
const SDP: &str = "thread/realtime/sdp";
const ERROR: &str = "thread/realtime/error";
const CLOSED: &str = "thread/realtime/closed";

/// The realtime notifications a session reads. The rest are transcripts, audio and items of
/// the call, which nothing here keeps, logs or counts against the session's inbox.
pub(crate) const READ: [&str; 4] = [STARTED, SDP, ERROR, CLOSED];

/// The session's call, if any.
#[derive(Default)]
pub(super) struct Calls {
    current: Option<Call>,
    /// The last call's stop got no `closed` in time. Until Codex says that the next call
    /// started, or that late `closed` comes, a realtime frame may still be the old call's.
    unconfirmed_stop: bool,
}

struct Call {
    id: u64,
    native: String,
    /// `thread/realtime/start` is written, so a stop reaches Codex after it.
    sent: bool,
    /// Set once the one stop is under way: how the call ends when Codex confirms it.
    stopping: Option<CallEnd>,
    /// Taken by the first answer, or by what ends the call before one.
    answer: Option<oneshot::Sender<Result<Sdp, CallFailure>>>,
    ended: oneshot::Sender<CallEnd>,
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

impl Calls {
    pub(super) fn active(&self) -> bool {
        self.current.is_some()
    }

    fn get(&mut self, id: u64) -> Option<&mut Call> {
        self.current.as_mut().filter(|call| call.id == id)
    }

    fn take(&mut self, id: u64) -> Option<Call> {
        self.current.take_if(|call| call.id == id)
    }

    /// The process, or the thread it held, is gone, and the call with it.
    pub(super) fn lost(&mut self) {
        self.unconfirmed_stop = false;
        if let Some(call) = self.current.take() {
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
    let model = launch::ThreadModel::of(&inner.listing(), &input.model_selection);
    inner
        .loaded_thread(Some(&input.runtime_policy), &model)
        .await
        .map_err(|_| CallFailure::Failed)?;
    let (answer_tx, answer) = oneshot::channel();
    let (ended_tx, ended) = oneshot::channel();
    {
        let mut state = inner.lock();
        if state.closed {
            return Err(CallFailure::Failed);
        }
        if state.calls.active() || runs_text(&state, &native) {
            return Err(CallFailure::Busy);
        }
        state.calls.current = Some(Call {
            id: input.call,
            native: native.clone(),
            sent: false,
            stopping: None,
            answer: Some(answer_tx),
            ended: ended_tx,
        });
    }
    let params = json!({
        "threadId": native,
        "version": "v3",
        "outputModality": "audio",
        "transport": {"type": "webrtc", "sdp": input.offer.expose()},
    });
    let setup = tokio::time::timeout(
        inner.call_setup_timeout,
        negotiate(inner, input.call, params, answer),
    );
    match setup.await.unwrap_or(Err(CallFailure::TimedOut)) {
        Ok(answer) => Ok(StartedCall { answer, ended }),
        Err(failure) => {
            // Codex may hold the call all the same, after an error or without an answer.
            stop(inner, input.call, CallEnd::Failed).await;
            Err(failure)
        }
    }
}

/// A turn, a goal that Codex may continue, or a turn start still settling.
fn runs_text(state: &State, native: &str) -> bool {
    state.mapper.thread_busy(native)
        || state.mapper.active_goal(native).is_some()
        || state.mapper.abandoned_start_open()
        || state.orphan_turns.contains_key(native)
}

async fn negotiate(
    inner: &Arc<Inner>,
    id: u64,
    params: Value,
    mut answer: oneshot::Receiver<Result<Sdp, CallFailure>>,
) -> Result<Sdp, CallFailure> {
    let sent = inner.server.send(START, params).await;
    if let Some(call) = inner.lock().calls.get(id) {
        call.sent = true;
    }
    inner.progressed.notify_waiters();
    let refused = |error: CallError| {
        // Codex answered no, or is gone: it holds no call that a stop could end.
        if !matches!(error, CallError::Timeout) {
            drop(inner.lock().calls.take(id));
            inner.progressed.notify_waiters();
        }
        refusal(&error)
    };
    let reply = sent.map_err(refused)?;
    let answered = tokio::select! {
        answered = &mut answer => answered,
        reply = reply.wait() => {
            reply.map_err(refused)?;
            answer.await
        }
    };
    answered.unwrap_or(Err(CallFailure::Failed))
}

/// Ends the call `id` as `end` and returns once the session let go of it. Repeats join the
/// stop under way; an id that is not the current call changes nothing.
pub(super) async fn stop(inner: &Arc<Inner>, id: u64, end: CallEnd) {
    let (native, first) = {
        let mut state = inner.lock();
        let Some(call) = state.calls.get(id) else {
            return;
        };
        let first = call.stopping.is_none();
        if first {
            call.stopping = Some(end);
            if let Some(answer) = call.answer.take() {
                let _ = answer.send(Err(failure_of(end)));
            }
        }
        (call.native.clone(), first)
    };
    let confirmed = tokio::time::timeout(inner.call_stop_timeout, async {
        if first {
            until(inner, id, |call| call.sent).await;
            let stopped = match inner.server.send(STOP, json!({"threadId": native})).await {
                Ok(reply) => reply.wait().await,
                Err(error) => Err(error),
            };
            if stopped.is_err() {
                return;
            }
        }
        until(inner, id, |_| false).await;
    })
    .await
    .is_ok();
    if first {
        let mut state = inner.lock();
        if let Some(call) = state.calls.take(id) {
            state.calls.unconfirmed_stop = !confirmed;
            call.finish(end);
        }
        drop(state);
        inner.progressed.notify_waiters();
    }
}

/// Waits until the call `id` is gone, or `ready` holds for it.
async fn until(inner: &Inner, id: u64, ready: impl Fn(&Call) -> bool) {
    loop {
        let progress = inner.progressed.notified();
        tokio::pin!(progress);
        progress.as_mut().enable();
        if inner.lock().calls.get(id).is_none_or(|call| ready(call)) {
            return;
        }
        progress.await;
    }
}

/// The session closes: its call ends before the thread is let go.
pub(super) async fn close(inner: &Arc<Inner>) {
    let current = inner.lock().calls.current.as_ref().map(|call| call.id);
    if let Some(id) = current {
        stop(inner, id, CallEnd::Lost).await;
    }
}

/// Ends the current call as lost, without waiting for it: the session dropped frames.
pub(super) fn interrupt(inner: &Arc<Inner>) {
    let inner = Arc::clone(inner);
    tokio::spawn(async move { close(&inner).await });
}

/// Reads one realtime notification. The driver calls this for every one of [`READ`].
pub(super) fn on_notification(inner: &Arc<Inner>, method: &str, params: &Value) {
    let mut state = inner.lock();
    let calls = &mut state.calls;
    if calls.unconfirmed_stop && matches!(method, STARTED | CLOSED) {
        calls.unconfirmed_stop = false;
        if method == CLOSED {
            return;
        }
    }
    if calls.unconfirmed_stop {
        return;
    }
    let Some(call) = calls
        .current
        .as_mut()
        .filter(|call| params["threadId"] == call.native.as_str())
    else {
        return;
    };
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
        ERROR if call.stopping.is_none() => match call.answer.take() {
            // The start waits for this, and stops the call.
            Some(answer) => drop(answer.send(Err(CallFailure::Failed))),
            None => {
                let inner = Arc::clone(inner);
                tokio::spawn(async move { stop(&inner, id, CallEnd::Failed).await });
            }
        },
        // While the stop is under way, only its own `closed` ends the call: another one, from
        // the far side, would leave the stop's to reach the next call.
        CLOSED if call.stopping.is_none() || params["reason"] == "requested" => {
            if let Some(call) = calls.take(id) {
                call.finish(CallEnd::Closed);
            }
        }
        _ => {}
    }
}

/// How long a call may take from its start to its SDP answer.
pub(crate) const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a stop waits for Codex to confirm it.
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(5);
