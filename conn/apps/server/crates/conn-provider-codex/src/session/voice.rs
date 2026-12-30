//! One realtime voice call on the session's native thread (`thread/realtime/*`).
//!
//! A task owns each call from the claim of the thread until its teardown, so a caller that
//! goes away at any point (its events are dropped) still ends the call. The signaling passes
//! through it once and is never logged or stored; a provider's error text can quote it, so only
//! a [`VoiceEnd`] leaves here.
//!
//! `thread/realtime/closed`, `error` and `sdp` name the thread but no call. A teardown
//! therefore waits for `closed` before it frees the thread. When that never came, the next call
//! first unloads the native thread: its `thread/closed` comes after everything the old call can
//! still say, so whatever comes later is the new call's.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use conn_provider::voice::{MAX_SEED_ITEMS, MAX_SEED_TOKENS};
use conn_provider::voice::{
    Sdp, StartVoiceInput, VoiceCall, VoiceEnd, VoiceEvent, VoiceRefusal, estimated_tokens,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, timeout, timeout_at};

use super::{CallError, CodexSession, Inner, State, launch, native_thread_id};

/// What the driver of the session's frames tells the call's task.
enum Signal {
    Answer(Option<Sdp>),
    Failed,
    Closed,
    /// The app-server is gone.
    Lost,
    /// The session closes or lost frames while the app-server goes on: the call must be stopped.
    SessionEnds,
}

/// The call that has the thread.
pub(super) struct Slot {
    id: u64,
    signals: mpsc::Sender<Signal>,
    /// `thread/realtime/start` went out: from here on the signals are this call's.
    sent: bool,
}

#[derive(Default)]
pub(super) struct Voice {
    slot: Option<Slot>,
    seq: u64,
    /// An earlier call was freed without its `closed`.
    unconfirmed: bool,
    /// The native thread's `thread/closed` came since [`separate_from_last_call`] asked.
    unloaded: bool,
}

impl Voice {
    pub(super) fn active(&self) -> bool {
        self.slot.is_some()
    }
}

fn slot_of(state: &mut State, id: u64) -> Option<&mut Slot> {
    state.voice.slot.as_mut().filter(|slot| slot.id == id)
}

/// A `thread/realtime/*` frame of the root thread, before the mapper reads it.
pub(super) fn frame(inner: &Inner, method: &str, params: &Value) {
    let mut state = inner.lock();
    let thread = params["threadId"].as_str();
    if thread.is_none() || state.thread.as_ref().map(|(root, _)| root.as_str()) != thread {
        return;
    }
    let voice = &mut state.voice;
    let closed = method == "thread/realtime/closed";
    // Before its own start a call has said nothing: this is an earlier one's.
    let Some(slot) = voice.slot.as_mut().filter(|slot| slot.sent) else {
        voice.unconfirmed &= !closed;
        return;
    };
    let signal = match method {
        "thread/realtime/sdp" => {
            Signal::Answer(params["sdp"].as_str().and_then(|s| Sdp::new(s.to_owned())))
        }
        "thread/realtime/error" => Signal::Failed,
        "thread/realtime/closed" => Signal::Closed,
        _ => return,
    };
    // Full: the task has more than one reason to end already.
    let _ = slot.signals.try_send(signal);
}

/// Codex unloaded the root thread, in order with the frames before it.
pub(super) fn unloaded(inner: &Inner, thread: &str) {
    let mut state = inner.lock();
    if state
        .thread
        .as_ref()
        .is_some_and(|(root, _)| root == thread)
    {
        state.voice.unloaded = true;
    }
}

/// The app-server is gone, and every call with it.
pub(super) fn lost(state: &mut State) {
    state.voice.unconfirmed = false;
    if let Some(slot) = &state.voice.slot {
        let _ = slot.signals.try_send(Signal::Lost);
    }
}

/// The session can no longer follow the call, which the app-server still runs.
pub(super) fn abandon(state: &State) {
    if let Some(slot) = &state.voice.slot {
        let _ = slot.signals.try_send(Signal::SessionEnds);
    }
}

/// Ends the call of a closing session and waits until it is stopped.
pub(super) async fn close(inner: &Inner) {
    abandon(&inner.lock());
    let ended = async {
        loop {
            let progressed = inner.progressed.notified();
            tokio::pin!(progressed);
            progressed.as_mut().enable();
            if !inner.lock().voice.active() {
                return;
            }
            progressed.await;
        }
    };
    let _ = timeout(inner.voice_close_timeout * 3, ended).await;
}

/// See [`conn_provider::Session::settle_voice_work`].
pub(super) async fn settle_work(inner: &Inner, linger: Duration, within: Duration) {
    let lingers = Instant::now() + linger;
    let gives_up = Instant::now() + within.max(linger);
    loop {
        let progressed = inner.progressed.notified();
        tokio::pin!(progressed);
        progressed.as_mut().enable();
        let now = Instant::now();
        let waits = {
            let mut state = inner.lock();
            if state.closed {
                return;
            }
            if now >= gives_up {
                state.mapper.forget_voice_work();
            }
            state.mapper.voice_work_waits()
        };
        if now >= lingers && !waits {
            return;
        }
        let next = if waits { gives_up } else { lingers };
        let _ = timeout_at(next, progressed).await;
    }
}

impl CodexSession {
    pub(super) fn start_voice(&self, input: StartVoiceInput) -> Result<VoiceCall, VoiceRefusal> {
        let inner = &self.inner;
        let native = native_thread_id(&input.provider_thread).ok_or(VoiceRefusal::Unavailable)?;
        let (events, receiver) = mpsc::channel(4);
        let (signals, inbox) = mpsc::channel(8);
        let hang_up = Arc::new(Notify::new());
        let id = {
            let mut state = inner.lock();
            if state.closed {
                return Err(VoiceRefusal::Unavailable);
            }
            match &state.thread {
                Some((root, _)) if *root != native => return Err(VoiceRefusal::Unavailable),
                Some(_) => {}
                None => {
                    state.thread = Some((native.clone(), None));
                    state.app_thread_id = Some(input.thread_id.as_str().to_owned());
                }
            }
            let mapper = &state.mapper;
            if state.voice.active()
                || mapper.thread_busy(&native)
                || mapper.voice_turn_waits()
                || mapper.voice_work_waits()
                || mapper.abandoned_start_open()
                || state.orphan_turns.contains_key(&native)
                || state.restart_loads.contains_key(&native)
                || mapper.goal_status(&native).as_deref() == Some("active")
                // The unload that parts the calls would end this work.
                || (state.voice.unconfirmed
                    && (!mapper.idle_targets(&native).is_empty()
                        || !mapper.open_child_threads().is_empty()))
            {
                return Err(VoiceRefusal::Busy);
            }
            state.mapper.remember_root_thread(
                &native,
                conn_contract::to_json(&input.provider_thread),
                false,
            );
            state.mapper.begin_voice(&native);
            state.voice.seq = state.voice.seq.wrapping_add(1);
            let id = state.voice.seq;
            state.voice.slot = Some(Slot {
                id,
                signals,
                sent: false,
            });
            id
        };
        tokio::spawn(run(
            Arc::clone(inner),
            id,
            native,
            input,
            inbox,
            events,
            Arc::clone(&hang_up),
        ));
        Ok(VoiceCall {
            events: receiver,
            hang_up,
        })
    }
}

/// `initialItems`, within Codex's limits whatever the caller sent.
fn initial_items(input: &StartVoiceInput) -> Vec<Value> {
    let mut tokens = 0;
    let mut items: Vec<Value> = input
        .seed
        .iter()
        .rev()
        .take(MAX_SEED_ITEMS)
        .take_while(|item| {
            tokens += estimated_tokens(&item.text);
            tokens <= MAX_SEED_TOKENS
        })
        .map(|item| json!({"role": item.role.as_str(), "text": item.text}))
        .collect();
    items.reverse();
    items
}

fn start_params(native: &str, input: &StartVoiceInput) -> Value {
    let mut params = json!({
        "threadId": native,
        "version": "v3",
        "outputModality": "audio",
        "transport": {"type": "webrtc", "sdp": input.offer.expose()},
    });
    let items = initial_items(input);
    if !items.is_empty() {
        params["initialItems"] = json!(items);
    }
    params
}

/// Codex without this realtime API, or a thread or account it is not offered to.
fn end_of(error: &CallError) -> VoiceEnd {
    match error {
        CallError::Rpc(e)
            if e.code == -32601
                || (e.code == -32600
                    && (e.message.contains("unknown variant")
                        || e.message.contains("not support"))) =>
        {
            VoiceEnd::Unsupported
        }
        CallError::Stopped => VoiceEnd::ProviderLost,
        CallError::Timeout => VoiceEnd::TimedOut,
        CallError::Rpc(_) | CallError::Spawn(_) => VoiceEnd::Failed,
    }
}

/// Unloads the native thread after a call whose end Codex never confirmed, and waits until the
/// last frame of its old life was read. The load that follows starts a new one.
async fn separate_from_last_call(inner: &Inner, native: &str) -> Result<(), VoiceEnd> {
    if !inner.lock().voice.unconfirmed {
        return Ok(());
    }
    if let Some(generation) = inner.server.generation() {
        inner.lock().voice.unloaded = false;
        let answer = inner
            .server
            .request_on(
                generation,
                "thread/unsubscribe",
                json!({"threadId": native}),
            )
            .await
            .map_err(|e| end_of(&e))?;
        inner.server.forget_loaded(native);
        if let Some((_, loaded_on)) = &mut inner.lock().thread {
            *loaded_on = None;
        }
        if answer["status"] != "notLoaded" {
            loop {
                let progressed = inner.progressed.notified();
                tokio::pin!(progressed);
                progressed.as_mut().enable();
                if inner.lock().voice.unloaded {
                    break;
                }
                progressed.await;
            }
        }
    }
    inner.lock().voice.unconfirmed = false;
    Ok(())
}

/// Loads the thread, gives it the settings a text turn would run with, and starts the call.
/// Codex starts the call's turns itself, so they take their permissions from the thread.
async fn set_up(
    inner: &Inner,
    id: u64,
    native: &str,
    input: &StartVoiceInput,
    sent: &AtomicBool,
) -> Result<(), VoiceEnd> {
    separate_from_last_call(inner, native).await?;
    let listing = inner.listing();
    let model = launch::ThreadModel::of(&listing, &input.model_selection);
    inner
        .loaded_thread(Some(&input.runtime_policy), &model)
        .await
        .map_err(|_| VoiceEnd::Failed)?;
    let generation = inner.server.generation().ok_or(VoiceEnd::ProviderLost)?;
    let mut settings = launch::turn_start_params(
        native,
        Value::Null,
        &input.runtime_policy,
        &input.model_selection,
        &listing,
        None,
        None,
        &[],
    );
    if let Some(settings) = settings.as_object_mut() {
        settings.remove("input");
    }
    inner
        .server
        .request_on(generation, "thread/settings/update", settings)
        .await
        .map_err(|e| end_of(&e))?;
    let params = start_params(native, input);
    {
        // The load may have started a turn, such as an active goal's.
        let mut state = inner.lock();
        if state.mapper.thread_busy(native) || state.orphan_turns.contains_key(native) {
            return Err(VoiceEnd::Failed);
        }
        slot_of(&mut state, id).ok_or(VoiceEnd::Failed)?.sent = true;
    }
    sent.store(true, Ordering::SeqCst);
    inner.server.carries_voice(generation);
    let result = inner
        .server
        .request_on(generation, "thread/realtime/start", params)
        .await;
    if matches!(result, Err(CallError::Rpc(_))) {
        // Codex refused it: there is no call to stop.
        sent.store(false, Ordering::SeqCst);
    }
    result.map(|_| ()).map_err(|e| end_of(&e))
}

async fn run(
    inner: Arc<Inner>,
    id: u64,
    native: String,
    input: StartVoiceInput,
    mut signals: mpsc::Receiver<Signal>,
    events: mpsc::Sender<VoiceEvent>,
    hang_up: Arc<Notify>,
) {
    let sent = AtomicBool::new(false);
    let mut closed = false;
    let mut lost = false;
    let end = {
        let set_up = set_up(&inner, id, &native, &input, &sent);
        tokio::pin!(set_up);
        let (mut ready, mut answered) = (false, false);
        loop {
            tokio::select! {
                biased;
                () = hang_up.notified() => break VoiceEnd::HungUp,
                () = events.closed() => break VoiceEnd::HungUp,
                signal = signals.recv() => match signal {
                    Some(Signal::Answer(Some(answer))) => {
                        if !answered {
                            answered = true;
                            let _ = events.try_send(VoiceEvent::Answer(answer));
                        }
                    }
                    Some(Signal::Closed) => {
                        closed = true;
                        break VoiceEnd::Closed;
                    }
                    Some(Signal::Lost) => {
                        lost = true;
                        break VoiceEnd::ProviderLost;
                    }
                    Some(Signal::SessionEnds) => break VoiceEnd::ProviderLost,
                    Some(Signal::Answer(None) | Signal::Failed) | None => break VoiceEnd::Failed,
                },
                result = &mut set_up, if !ready => match result {
                    Ok(()) => ready = true,
                    Err(end) => break end,
                },
                () = tokio::time::sleep_until(input.deadline), if !(ready && answered) => {
                    break VoiceEnd::TimedOut;
                }
            }
        }
    };
    let sent = sent.into_inner();
    if sent && !closed && !lost {
        closed = stop(&inner, &native, &mut signals).await;
    }
    {
        let mut state = inner.lock();
        if slot_of(&mut state, id).is_some() {
            state.voice.slot = None;
            state.voice.unconfirmed = sent && !closed && inner.server.generation().is_some();
            state.mapper.end_voice();
        }
    }
    inner.progressed.notify_waiters();
    let _ = events.try_send(VoiceEvent::Ended(end));
}

/// `thread/realtime/stop`, then the wait for Codex to close the call. Answers whether it did.
async fn stop(inner: &Inner, native: &str, signals: &mut mpsc::Receiver<Signal>) -> bool {
    if let Some(generation) = inner.server.generation() {
        let request = inner.server.request_on(
            generation,
            "thread/realtime/stop",
            json!({"threadId": native}),
        );
        let _ = timeout(inner.voice_close_timeout, request).await;
    }
    let until = Instant::now() + inner.voice_close_timeout;
    while let Ok(Some(signal)) = timeout_at(until, signals.recv()).await {
        match signal {
            Signal::Closed | Signal::Lost => return true,
            Signal::Answer(_) | Signal::Failed | Signal::SessionEnds => {}
        }
    }
    false
}
