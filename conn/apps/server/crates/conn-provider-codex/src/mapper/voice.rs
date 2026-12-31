//! Turns Codex starts on its own for something said in a voice call.
//!
//! What Codex 0.180.0 does: the voice model hands a request over, and Codex starts a turn for it
//! (`turn/started` with no `turn/start` behind it) or adds it to the turn that runs. An accepted
//! turn goes on after the hang-up. Codex gives a `turn/start` sent meanwhile the id of that same
//! turn, so no text may start while one is open ([`Mapper::thread_busy`]).
//!
//! Such a turn has no run yet. It is parked: the engine is asked for a run
//! ([`ContinuationRequest::voice_turn`]), and every frame that follows is held in its order until
//! the run takes the turn ([`Mapper::take_voice_turn`]). From then on it is an ordinary turn of
//! that run. Nothing is sent to Codex for any of this.
//!
//! One turn has one run. While a text of Conn's starts ([`Mapper::text_starting`]), a new turn may be
//! the text's own, or a request's that Codex puts the text into. So it is parked, but the engine hears
//! of it only once the start's answer names another turn ([`Mapper::ask_for_run`]). When the engine was
//! asked already, before the text started, and the text gets that turn, the request is taken back
//! ([`ProviderEvent::VoiceTurnTaken`]).
//!
//! What Codex announces before it takes a request is a hint, and ends with the call or with the next
//! text ([`Mapper::end_call`]). Only a hint-free signal, the turn's own id in `turnInputAccepted`,
//! outranks a start of Conn's.
//!
//! What was said is history only as `transcriptSegment` items (`speech.rs`). The turn repeats it in
//! two wrapped copies: its own `userMessage`, and `turnInputAccepted`, whose `sourceEventIds` are the
//! item ids of the segments. Neither adds anything to the thread. `turnInputAccepted` says which turn
//! is a voice turn, and may come before or after that turn starts, or not at all.
//!
//! What fails in a voice turn keeps its class, reason and known code. Codex's text may quote SDP or
//! what a private service said, so it is replaced where it is read: the turn's failure
//! ([`safe_failure`]), a tool's ([`TOOL_FAILED`]) and a subagent's ([`CHILD_FAILED`]). It counts where an
//! error is told, not who failed: a voice turn may wait for a subagent of an earlier typed turn.

use std::collections::{HashSet, VecDeque};

use conn_contract::to_json;
use conn_provider::{ContinuationRequest, ProviderEvent, TurnInput};
use serde_json::{Value, json};

use super::{AbandonedStart, ENDED_TURNS_KEPT, Env, Mapper, Out, PendingTurn};
use crate::protocol::Inbound;

/// How many turns named by a `turnInputAccepted` before they started are remembered.
const ACCEPTED_KEPT: usize = 16;
/// Past this many held frames the streaming deltas are dropped: the finished items repeat them.
const HELD_WITH_DELTAS: usize = 1_024;
/// What a parked turn may hold at most. The engine takes it within milliseconds, so only a turn
/// nobody takes gets there. It is stopped then, and fails when its run comes.
const HELD_FRAMES: usize = 8_192;
const HELD_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Voice {
    /// The root threads with a call, or with one that ended since their last text.
    called: HashSet<String>,
    /// The threads where a request was handed over while no turn ran: the next turn is its turn.
    requested: HashSet<String>,
    /// Turns that `turnInputAccepted` named before they started, oldest first.
    accepted: VecDeque<String>,
    /// The thread where a text of Conn's starts, until Codex answers it.
    starting: Option<String>,
    parked: Option<Parked>,
    /// The parked turn's frames, and what else came that may belong to it, in order.
    held: VecDeque<Inbound>,
    /// The subagents that the held frames name.
    held_children: HashSet<String>,
    held_bytes: usize,
    /// The process ended while the turn was parked.
    exited: bool,
}

struct Parked {
    native_thread: String,
    native_turn: String,
    started_at: String,
    /// The engine was asked for its run.
    asked: bool,
    /// Codex ended it.
    ended: bool,
    /// Too much was held: the turn was told to stop.
    overflowed: bool,
}

impl Voice {
    pub(super) fn parked_on(&self, native_thread: &str) -> bool {
        self.parked
            .as_ref()
            .is_some_and(|parked| parked.native_thread == native_thread)
    }

    /// The parked turn: (native thread, native turn).
    pub(super) fn parked(&self) -> Option<(String, String)> {
        self.parked
            .as_ref()
            .map(|parked| (parked.native_thread.clone(), parked.native_turn.clone()))
    }

    #[cfg(test)]
    pub(super) fn sizes(&self) -> usize {
        self.called.len() + self.requested.len() + self.accepted.len() + self.held.len()
    }

    /// The session closed: nothing takes the parked turn any more.
    pub(super) fn forget(&mut self) {
        *self = Self::default();
    }

    /// The process is gone. A parked turn ends when its run takes it, after what it did.
    pub(super) fn process_ended(&mut self) {
        self.requested.clear();
        self.accepted.clear();
        self.exited = self.parked.is_some();
    }
}

/// Whether the session reads this realtime item beside what was said: Codex handed a request over,
/// or says which turn took it.
pub(crate) fn is_handoff(method: &str, params: &Value) -> bool {
    let kind = params["item"]["type"].as_str();
    (method == "thread/realtime/itemAdded" && kind == Some("handoff_request"))
        || (method == "thread/realtime/item/completed" && kind == Some("turnInputAccepted"))
}

/// What stands for the error of a tool, or of a subagent, in a voice turn.
pub(super) const TOOL_FAILED: &str = "The tool call failed.";
pub(super) const CHILD_FAILED: &str = "The subagent failed.";
pub(super) const CHILD_STOPPED: &str = "The subagent was stopped.";

/// The text that stands for a voice turn's failure of this class and code.
fn safe_text(class: &str, code: Option<&str>) -> &'static str {
    match (class, code) {
        ("usage_limit", _) => "Codex reached its usage limit during the spoken request.",
        (_, Some("codex_process_exited")) => "Codex stopped before the spoken request ended.",
        ("transport_error", _) => "Codex lost its connection during the spoken request.",
        _ => "Codex could not finish the spoken request.",
    }
}

/// Codex's own error codes (`CodexErrorInfo`), and Conn's. The wire also allows any other text.
fn known_code(code: &str) -> bool {
    matches!(
        code,
        "contextWindowExceeded"
            | "sessionBudgetExceeded"
            | "usageLimitExceeded"
            | "apiKeySpendLimitExceeded"
            | "projectSpendLimitExceeded"
            | "organizationSpendLimitExceeded"
            | "gatewaySpendLimitExceeded"
            | "rateLimitExceeded"
            | "flexUnavailable"
            | "serverOverloaded"
            | "modelNotFound"
            | "policyCapacityUnavailable"
            | "inferenceHookDenied"
            | "cyberPolicy"
            | "bioPolicy"
            | "misalignmentPolicyViolation"
            | "tooManyDenials"
            | "httpConnectionFailed"
            | "responseStreamConnectionFailed"
            | "internalServerError"
            | "unauthorized"
            | "badRequest"
            | "threadRollbackFailed"
            | "sandboxError"
            | "responseStreamDisconnected"
            | "responseTooManyFailedAttempts"
            | "activeTurnNotSteerable"
            | "other"
            | "invalid_encrypted_content"
            | "subscription_sharing_usage_limit_exceeded"
            | "subscription_sharing_workplace_individual_usage_limit_exceeded"
            | "codex_process_exited"
    )
}

/// Takes the provider's own words out of a voice turn's failure.
pub(super) fn safe_failure(failure: &mut Value) {
    let known = failure["code"].as_str().filter(|code| known_code(code));
    let text = safe_text(failure["class"].as_str().unwrap_or_default(), known);
    let code = json!(known);
    failure["message"] = json!(text);
    failure["code"] = code;
}

impl<E: Env> Mapper<E> {
    /// A voice call starts on the thread, so Codex may start turns there from now on.
    pub fn begin_call(&mut self, native_thread: &str) {
        self.voice.called.insert(native_thread.to_owned());
        self.voice.requested.remove(native_thread);
    }

    /// The thread's call is over and all its frames are here: from now on Codex starts nothing for
    /// it, and what it announced and never took is void.
    pub fn end_call(&mut self, native_thread: &str) {
        self.voice.called.remove(native_thread);
        self.voice.requested.remove(native_thread);
    }

    /// A text starts on the thread. Until [`Self::text_started`], a turn that Codex starts there may
    /// turn out to be the text's. What a slow call announced before says nothing about it.
    pub fn text_starting(&mut self, native_thread: &str) {
        self.voice.requested.remove(native_thread);
        self.voice.starting = Some(native_thread.to_owned());
    }

    /// The text's start was answered, or came to nothing.
    pub fn text_started(&mut self) {
        self.voice.starting = None;
    }

    /// Whether Codex still runs a voice turn that no run took yet.
    pub fn voice_turn_open(&self, native_thread: &str) -> bool {
        let parked = self.voice.parked.as_ref();
        parked.is_some_and(|parked| parked.native_thread == native_thread && !parked.ended)
    }

    /// Codex shows what a request said as the input of the turn that took it. In a turn that text
    /// started, this is the only sign of the request that comes for certain.
    pub(super) fn voice_input(&mut self, native_turn: &str, item: &Value) {
        let wrapped = |part: &Value| {
            part["text"]
                .as_str()
                .is_some_and(|text| text.trim_start().starts_with("<realtime_delegation>"))
        };
        if item["clientId"].is_null()
            && self
                .turns
                .get(native_turn)
                .is_some_and(|turn| self.voice.called.contains(&turn.native_thread_id))
            && item["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(wrapped))
        {
            self.mark_voice(native_turn);
        }
    }

    /// Whether [`Self::end_call`] is still due.
    pub fn had_call(&self, native_thread: &str) -> bool {
        self.voice.called.contains(native_thread)
    }

    /// Whether the turn, running or completed with commands left, answers something said in a
    /// call. Codex's text about it stays out of errors and logs. Ask before a request about the
    /// turn goes out: it may be gone when the answer comes.
    pub fn is_voice_turn(&self, native_turn: &str) -> bool {
        let settled = self.settled.iter().map(|settled| &settled.turn);
        self.turns
            .values()
            .chain(settled)
            .any(|turn| turn.voice && turn.native_turn_id == native_turn)
    }

    /// Codex handed a request over (`thread/realtime/itemAdded`). With a turn running it joins
    /// that turn, else its own turn comes next. Beside a start of Conn's it says nothing certain.
    pub(super) fn voice_requested(&mut self, p: &Value) {
        let Some(thread) = p["threadId"].as_str() else {
            return;
        };
        if self.voice.called.contains(thread) && !self.thread_busy(thread) {
            self.voice.requested.insert(thread.to_owned());
        }
    }

    /// `turnInputAccepted`: `turnId` took what the segments in `sourceEventIds` say. Those
    /// segments are the history, so its `input`, which wraps the same words, is left alone.
    pub(super) fn voice_accepted(&mut self, p: &Value) {
        let Some(native_turn) = p["item"]["turnId"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        if self.turns.contains_key(native_turn) {
            self.mark_voice(native_turn);
            return;
        }
        let parked = self.voice.parked.as_ref();
        if parked.is_some_and(|parked| parked.native_turn == native_turn)
            || self.voice.accepted.iter().any(|turn| turn == native_turn)
            || self.ended.iter().any(|turn| turn == native_turn)
        {
            return;
        }
        if self.voice.accepted.len() >= ACCEPTED_KEPT {
            self.voice.accepted.pop_front();
        }
        self.voice.accepted.push_back(native_turn.to_owned());
    }

    /// The running turn, and what it spawned, answers something said in a call.
    fn mark_voice(&mut self, native_turn: &str) {
        let children = self.mark_voice_children(native_turn);
        for turn in self.turns.values_mut() {
            turn.voice |= turn.native_turn_id == native_turn
                || turn.subagent.as_ref().is_some_and(|c| children.contains(c));
        }
    }

    /// Whether `turnInputAccepted` named this turn before it was registered.
    pub(super) fn voice_named(&mut self, native_turn: &str) -> bool {
        let before = self.voice.accepted.len();
        self.voice.accepted.retain(|turn| turn != native_turn);
        self.voice.accepted.len() != before
    }

    fn runs_turn(&self, native_thread: &str) -> bool {
        self.turns
            .values()
            .any(|turn| turn.native_thread_id == native_thread)
    }

    /// A `turn/started` of a turn the mapper does not know. Parks it when it is a voice turn, and
    /// says whether it dealt with it.
    pub(super) fn voice_turn_started(
        &mut self,
        native_thread: &str,
        native_turn: &str,
        started_at: &str,
        out: &mut Vec<Out>,
    ) -> bool {
        if native_turn.is_empty() || !self.voice.called.contains(native_thread) {
            return false;
        }
        // Said again after its end: the work is done.
        if self.ended.iter().any(|turn| turn == native_turn) {
            return true;
        }
        let requested = self.voice.requested.remove(native_thread);
        let named = self.voice_named(native_turn) || requested;
        // Text that starts here, and a goal Codex continues, start turns too. What a held run
        // continues with is that run's, whoever asked for it. A `turn/start` gets its turn's id as
        // its answer, which decides later. A compaction gets none.
        let theirs = match self.pending_turns.get(native_thread) {
            Some(pending) => !pending.answered,
            None => {
                self.voice.starting.as_deref() != Some(native_thread)
                    && self.goal_continues(native_thread)
            }
        };
        if self.goal_holds(native_thread) || (!named && theirs) {
            if named {
                self.voice.accepted.push_back(native_turn.to_owned());
            }
            return false;
        }
        if self.root_thread(native_thread).is_none() {
            return false;
        }
        self.voice.parked = Some(Parked {
            native_thread: native_thread.to_owned(),
            native_turn: native_turn.to_owned(),
            started_at: started_at.to_owned(),
            asked: false,
            ended: false,
            overflowed: false,
        });
        self.ask_for_run(out);
        true
    }

    /// Asks the engine for the parked turn's run, once no start of Conn's can turn out to be it.
    pub fn ask_for_run(&mut self, out: &mut Vec<Out>) {
        let Some(parked) = self.voice.parked.as_ref().filter(|parked| !parked.asked) else {
            return;
        };
        let unnamed_start = self
            .abandoned
            .as_ref()
            .is_some_and(|start| start.native_turn_id.is_none());
        if unnamed_start
            || self.voice.starting.as_ref() == Some(&parked.native_thread)
            || self.pending_turns.contains_key(&parked.native_thread)
        {
            return;
        }
        let Some(thread) = self.root_thread(&parked.native_thread) else {
            return;
        };
        let id = |key: &str| thread[key].as_str().unwrap_or_default().to_owned();
        let (thread_id, provider_thread_id) = (id("appThreadId"), id("id"));
        let native_turn = parked.native_turn.clone();
        if let Some(parked) = &mut self.voice.parked {
            parked.asked = true;
        }
        out.push(Out::Event(ProviderEvent::ContinuationRequested(
            ContinuationRequest {
                thread_id: thread_id.into(),
                provider_thread_id: provider_thread_id.into(),
                detail: None,
                notification: None,
                delivery: None,
                voice_turn: Some(native_turn),
            },
        )));
    }

    /// Whether a frame waits with the parked turn: its own, its subagents', and what names no turn
    /// that is known. A turn that has its run goes on. Once one runs on the parked turn's thread,
    /// that turn has ended, so nothing unknown is its any more.
    fn waits(&self, parked: &Parked, method: &str, params: &Value) -> bool {
        let turn = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        if turn == Some(parked.native_turn.as_str()) {
            return true;
        }
        if turn.is_some_and(|turn| self.turns.contains_key(turn)) {
            return false;
        }
        let thread = params["threadId"].as_str().unwrap_or_default();
        if self.voice.held_children.contains(thread) {
            return true;
        }
        let starts = method == "turn/started" && thread == parked.native_thread;
        let start = self.pending_turns.get(&parked.native_thread);
        let compacts = starts && start.is_some_and(|start| !start.answered);
        !compacts && (starts || !self.runs_turn(&parked.native_thread))
    }

    /// Keeps a frame for the parked turn. Gives it back when nothing is parked, or when it does
    /// not wait for a run: another turn's, what was said, and which turn took it.
    pub(super) fn hold_frame(&mut self, inbound: Inbound, out: &mut Vec<Out>) -> Option<Inbound> {
        if let Some(parked) = &self.voice.parked
            && let Inbound::Notification { method, params }
            | Inbound::Request { method, params, .. } = &inbound
            && !self.waits(parked, method, params)
        {
            return Some(inbound);
        }
        let Some(parked) = &mut self.voice.parked else {
            return Some(inbound);
        };
        let (method, params) = match &inbound {
            Inbound::Notification { method, .. } if method.starts_with("thread/realtime/") => {
                return Some(inbound);
            }
            Inbound::Notification { method, params } | Inbound::Request { method, params, .. } => {
                (method.as_str(), params)
            }
            Inbound::Response { .. } | Inbound::Invalid(_) => return Some(inbound),
        };
        let own = |id: &Value| id.as_str() == Some(parked.native_turn.as_str());
        let ends = method == "turn/completed" && own(&params["turn"]["id"]);
        parked.ended |= ends;
        // Said again.
        if method == "turn/started" && own(&params["turn"]["id"]) {
            return None;
        }
        if !ends {
            let full = self.voice.held.len() >= HELD_WITH_DELTAS;
            if parked.overflowed || (full && crate::client::is_delta(&inbound)) {
                return None;
            }
        }
        let bytes = params.to_string().len();
        if !ends
            && (self.voice.held.len() >= HELD_FRAMES
                || self.voice.held_bytes.saturating_add(bytes) > HELD_BYTES)
        {
            parked.overflowed = true;
            out.push(Out::InterruptAbandoned {
                thread: parked.native_thread.clone(),
                turn: parked.native_turn.clone(),
            });
            self.voice.held.clear();
            self.voice.held_bytes = 0;
            return None;
        }
        self.voice
            .held_children
            .extend(crate::client::named_children(params));
        self.voice.held_bytes = self.voice.held_bytes.saturating_add(bytes);
        self.voice.held.push_back(inbound);
        None
    }

    /// The run of `input` takes the parked turn `native_turn` with all it did so far. `None`: no
    /// such turn is parked.
    pub fn take_voice_turn(&mut self, native_turn: &str, input: &TurnInput) -> Option<Vec<Out>> {
        if self.voice.parked.as_ref()?.native_turn != native_turn {
            return None;
        }
        let native_thread = self.voice.parked.as_ref()?.native_thread.clone();
        self.limited_item = None;
        self.remember_root_thread(&native_thread, to_json(&input.provider_thread), false);
        let mut out = Vec::new();
        self.unpark(PendingTurn::of(input), &mut out);
        self.publish_background(&mut out);
        Some(out)
    }

    /// Codex put the text of `pending`'s run into the parked turn: that run owns it now.
    pub(super) fn text_takes(&mut self, pending: PendingTurn, out: &mut Vec<Out>) {
        if let Some(parked) = self.voice.parked.as_ref().filter(|parked| parked.asked) {
            out.push(Out::Event(ProviderEvent::VoiceTurnTaken {
                thread_id: pending.thread_id.as_str().into(),
                voice_turn: parked.native_turn.clone(),
            }));
        }
        self.unpark(pending, out);
    }

    /// Registers the parked turn for `pending`'s run and goes on with what was held.
    pub(super) fn unpark(&mut self, mut pending: PendingTurn, out: &mut Vec<Out>) {
        let Some(parked) = self.voice.parked.take() else {
            return;
        };
        pending.voice = true;
        self.register(
            &parked.native_thread,
            &parked.native_turn,
            pending,
            parked.started_at,
            out,
        );
        if parked.overflowed
            && let Some(turn) = self.turns.get_mut(&parked.native_turn)
        {
            turn.fails_with = Some(safe_text("provider_error", None).to_owned());
        }
        self.release_frames(out);
    }

    /// A start of Conn's got a turn of its own beside the parked one: what was held of it goes on.
    pub(super) fn pass_frames(&mut self, out: &mut Vec<Out>) {
        self.voice.held_bytes = 0;
        for frame in std::mem::take(&mut self.voice.held) {
            self.take(frame, out);
        }
    }

    /// No run takes the parked turn `native_turn`: Codex is told to stop it, and none of its
    /// frames become events. The next start waits for its end, as after a Stop that abandoned a
    /// start.
    pub fn refuse_voice_turn(&mut self, native_turn: &str) -> Vec<Out> {
        let mut out = Vec::new();
        let ours = |parked: &mut Parked| parked.native_turn == native_turn;
        let Some(parked) = self.voice.parked.take_if(ours) else {
            return out;
        };
        if self.voice.exited {
            self.ended.push_back(parked.native_turn);
            while self.ended.len() > ENDED_TURNS_KEPT {
                self.ended.pop_front();
            }
        } else {
            self.abandoned_seq = self.abandoned_seq.wrapping_add(1);
            self.abandoned = Some(AbandonedStart {
                id: self.abandoned_seq,
                native_thread_id: parked.native_thread.clone(),
                native_turn_id: Some(parked.native_turn.clone()),
            });
            self.stop_abandoned_turn(&parked.native_thread, &parked.native_turn, &mut out);
        }
        self.release_frames(&mut out);
        self.publish_background(&mut out);
        out
    }

    /// Handles the held frames in order, up to the start of another voice turn: that one is parked
    /// with the rest of them.
    fn release_frames(&mut self, out: &mut Vec<Out>) {
        let from = out.len();
        while self.voice.parked.is_none()
            && let Some(frame) = self.voice.held.pop_front()
        {
            self.take(frame, out);
        }
        if self.voice.parked.is_none() {
            self.voice.held_bytes = 0;
            self.voice.held_children.clear();
            if std::mem::take(&mut self.voice.exited) {
                out.extend(self.on_exit(false, ""));
            }
        }
        // The engine hears of the next voice turn before this one's end, so no text starts
        // between them.
        let asks = |o: &Out| matches!(o, Out::Event(ProviderEvent::ContinuationRequested(request)) if request.voice_turn.is_some());
        if let Some(at) = out.iter().skip(from).position(asks) {
            let ask = out.remove(from + at);
            out.insert(from, ask);
        }
    }
}
