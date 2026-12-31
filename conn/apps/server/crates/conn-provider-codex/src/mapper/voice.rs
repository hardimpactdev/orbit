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
//! What was said is history only as `transcriptSegment` items (`speech.rs`). The turn repeats it in
//! two wrapped copies: its own `userMessage`, and `turnInputAccepted`, whose `sourceEventIds` are the
//! item ids of the segments. Neither adds anything to the thread. `turnInputAccepted` says which turn
//! is a voice turn, and may come before or after that turn starts, or not at all.
//!
//! The failure of a voice turn keeps its class, reason and known code. Its text may quote SDP or
//! what a private service said, so it is replaced ([`safe_failure`]).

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
    /// The root threads that had a call.
    called: HashSet<String>,
    /// The threads where a request was handed over while no turn ran: the next turn is its turn.
    requested: HashSet<String>,
    /// Turns that `turnInputAccepted` named before they started, oldest first.
    accepted: VecDeque<String>,
    parked: Option<Parked>,
    /// Every frame since the parked turn started, in order.
    held: VecDeque<Inbound>,
    held_bytes: usize,
    /// The process ended while the turn was parked.
    exited: bool,
}

struct Parked {
    native_thread: String,
    native_turn: String,
    started_at: String,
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

    /// Whether the turn answers something said in a call. Its failure text stays out of errors
    /// and logs.
    pub fn is_voice_turn(&self, native_turn: &str) -> bool {
        self.turns.get(native_turn).is_some_and(|turn| turn.voice)
    }

    /// Codex handed a request over (`thread/realtime/itemAdded`). With a turn running it joins
    /// that turn, else its own turn comes next.
    pub(super) fn voice_requested(&mut self, p: &Value) {
        let Some(thread) = p["threadId"].as_str() else {
            return;
        };
        if self.voice.called.contains(thread)
            && !self.runs_turn(thread)
            && !self.voice.parked_on(thread)
        {
            self.voice.requested.insert(thread.to_owned());
        }
    }

    /// `turnInputAccepted`: `turnId` took what the segments in `sourceEventIds` say. Those
    /// segments are the history, so its `input`, which wraps the same words, is left alone.
    pub(super) fn voice_accepted(&mut self, p: &Value) {
        let Some(native_turn) = p["item"]["turnId"].as_str().filter(|id| !id.is_empty()) else {
            return;
        };
        if let Some(turn) = self.turns.get_mut(native_turn) {
            turn.voice = true;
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
        // continues with is that run's, whoever asked for it.
        if self.goal_holds(native_thread)
            || (!named
                && (self.pending_turns.contains_key(native_thread)
                    || self.goal_continues(native_thread)))
        {
            if named {
                self.voice.accepted.push_back(native_turn.to_owned());
            }
            return false;
        }
        let Some(thread) = self.root_thread(native_thread) else {
            return false;
        };
        let id = |key: &str| thread[key].as_str().unwrap_or_default().to_owned();
        let (thread_id, provider_thread_id) = (id("appThreadId"), id("id"));
        self.voice.parked = Some(Parked {
            native_thread: native_thread.to_owned(),
            native_turn: native_turn.to_owned(),
            started_at: started_at.to_owned(),
            overflowed: false,
        });
        out.push(Out::Event(ProviderEvent::ContinuationRequested(
            ContinuationRequest {
                thread_id: thread_id.into(),
                provider_thread_id: provider_thread_id.into(),
                detail: None,
                notification: None,
                delivery: None,
                voice_turn: Some(native_turn.to_owned()),
            },
        )));
        true
    }

    /// Keeps a frame for the parked turn. Gives it back when nothing is parked, or when it does
    /// not wait for a run: what was said, and which turn took it.
    pub(super) fn hold_frame(&mut self, inbound: Inbound, out: &mut Vec<Out>) -> Option<Inbound> {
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
