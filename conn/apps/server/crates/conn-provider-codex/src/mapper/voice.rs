//! Realtime voice on the session's root thread.
//!
//! A call makes two kinds of history:
//!
//! - **Speech.** `thread/realtime/item/completed` brings each `transcriptSegment` once Codex
//!   committed it. It becomes one message, keyed by native thread, realtime session and item,
//!   so a repeated frame rewrites the same rows. The other transcript frames repeat it, and the
//!   `input` of a handoff wraps it in instructions, so neither is ever shown.
//! - **Turns Codex starts by itself** (a handoff). Such a turn is parked: its frames wait here
//!   while the engine makes a run for it, asked for once with `continuation.requested`. The
//!   run's start then registers the turn and plays the frames. Nothing is sent to Codex.
//!
//! `turnInputAccepted` names the segments a turn answers, by item id within its own realtime
//! session. Their messages then join its run; all other speech has none, whatever runs.
//!
//! What Codex says about a failed voice turn can quote the signaling. One filter takes it out of
//! every frame of such a turn before anything reads it ([`Mapper::without_provider_text`]).
//!
//! An accepted input is work, also while its turn has not started and after the call ended
//! ([`Mapper::voice_work_waits`]).

use std::collections::{HashSet, VecDeque};

use conn_provider::voice::VOICE_DELIVERY;
use serde_json::{Value, json};

use crate::client::named_children;

use super::{
    AbandonedStart, DRIVER, Env, Inbound, Mapper, Out, TurnInput, failure_json, ids, ms_time,
    push_event, ref_strong, retries,
};

/// Turns waiting for their run. Codex runs one turn at a time on a thread.
const MAX_PARKED: usize = 8;
/// What one parked turn holds. A run starts within moments, so more than this means it does
/// not come, or the turn runs away.
const MAX_PARKED_FRAMES: usize = 1024;
const MAX_PARKED_BYTES: usize = 8 * 1024 * 1024;
/// Accepted inputs, voice turns and segments remembered to match the one with the other.
const MAX_ACCEPTED: usize = 64;
const MAX_SPOKEN: usize = 64;
const MAX_SPOKEN_BYTES: usize = 1024 * 1024;

const NOTICE: &str = "Voice request";
/// What a voice turn's failure says instead of the provider's words.
const FAILED: &str = "Codex could not finish the voice request.";
const TOOL_FAILED: &str = "The tool call failed.";
pub(super) const LOST: &str = "Codex stopped before it finished the voice request.";
const OVERFLOW: &str =
    "Codex reported more of this voice request than Conn could hold before its run started.";

#[derive(Default)]
pub(super) struct Voice {
    /// The thread of the latest call.
    native: Option<String>,
    /// A call is being set up, runs or is being torn down.
    live: bool,
    /// Each `turnInputAccepted`, oldest first.
    accepted: VecDeque<Accepted>,
    /// Accepted turns that Stop cancelled before they started.
    cancelled: VecDeque<String>,
    /// Voice turns that got a run: native turn id, run id.
    runs: VecDeque<(String, String)>,
    spoken: VecDeque<Spoken>,
    parked: VecDeque<Parked>,
}

struct Accepted {
    turn: String,
    /// The keys ([`speech_key`]) of its source segments.
    sources: Vec<String>,
    /// Its turn has not started.
    waits: bool,
}

/// A segment already shown, kept so a later `turnInputAccepted` can link it to a run.
struct Spoken {
    /// The native item id.
    item: String,
    /// [`speech_key`].
    key: String,
    user: bool,
    text: String,
    at: String,
    linked: bool,
}

struct Parked {
    turn: String,
    started_at: String,
    frames: Vec<Inbound>,
    /// Subagents its frames name. Their frames wait with it.
    children: HashSet<String>,
    bytes: usize,
    overflow: bool,
    /// `turn/completed` came.
    ended: bool,
    /// The app-server or the session went away: whether that was expected, and why.
    gone: Option<(bool, String)>,
}

impl Voice {
    fn run_of(&self, turn: &str) -> Option<&str> {
        self.runs
            .iter()
            .find(|(t, _)| t == turn)
            .map(|(_, run)| run.as_str())
    }

    /// The run whose turn answers the segment `key`, once both are known.
    fn run_for(&self, key: &str) -> Option<String> {
        self.accepted
            .iter()
            .filter(|a| a.sources.iter().any(|s| s == key))
            .find_map(|a| self.run_of(&a.turn))
            .map(str::to_owned)
    }

    #[cfg(test)]
    pub(super) fn sizes(&self) -> usize {
        self.accepted.len()
            + self.cancelled.len()
            + self.runs.len()
            + self.spoken.len()
            + self.parked.len()
    }
}

/// The one identity of an utterance. Codex numbers the items of each realtime session afresh.
fn speech_key(thread: &str, session: &str, item: &str) -> String {
    ids::join_id(
        "voice",
        &["thread", thread, "session", session, "item", item],
    )
}

/// Codex 0.180.0's error codes (`CodexErrorInfo`). A code Conn does not know is only text.
const ERROR_CODES: &[&str] = &[
    "contextWindowExceeded",
    "sessionBudgetExceeded",
    "usageLimitExceeded",
    "apiKeySpendLimitExceeded",
    "projectSpendLimitExceeded",
    "organizationSpendLimitExceeded",
    "gatewaySpendLimitExceeded",
    "rateLimitExceeded",
    "flexUnavailable",
    "serverOverloaded",
    "modelNotFound",
    "policyCapacityUnavailable",
    "cyberPolicy",
    "bioPolicy",
    "misalignmentPolicyViolation",
    "tooManyDenials",
    "internalServerError",
    "unauthorized",
    "badRequest",
    "threadRollbackFailed",
    "sandboxError",
    "inferenceHookDenied",
    "httpConnectionFailed",
    "responseStreamConnectionFailed",
    "responseStreamDisconnected",
    "responseTooManyFailedAttempts",
    "activeTurnNotSteerable",
];
/// More attempts than any client makes: a larger pair of numbers is part of a text.
const MAX_ATTEMPTS: i64 = 100;

fn known_code(code: &str) -> &'static str {
    ERROR_CODES
        .iter()
        .find(|known| **known == code)
        .copied()
        .unwrap_or("other")
}

/// What classifies a Codex error, in the same shape and in Conn's own words: a known code, its
/// HTTP status, the retry count and the account codes Conn knows.
fn classified(error: &Value) -> Value {
    let texts = ["additionalDetails", "message"].map(|key| error[key].as_str().unwrap_or(""));
    let account = texts
        .iter()
        .map(|text| failure_json("", text, None, None))
        .find_map(|known| known["code"].as_str().map(str::to_owned));
    let attempts =
        retries::progress(texts[1]).filter(|(attempt, max)| attempt <= max && *max <= MAX_ATTEMPTS);
    let message = match (account, attempts) {
        (Some(account), _) => account,
        (None, Some((attempt, max))) => format!("{FAILED} Attempt {attempt}/{max}."),
        (None, None) => FAILED.to_owned(),
    };
    let info = match &error["codexErrorInfo"] {
        Value::String(code) => json!(known_code(code)),
        Value::Object(info) => match info.iter().next() {
            Some((code, detail)) => {
                let status = detail["httpStatusCode"]
                    .as_u64()
                    .filter(|status| (100..600).contains(status));
                json!({known_code(code): {"httpStatusCode": status}})
            }
            None => Value::Null,
        },
        _ => Value::Null,
    };
    json!({"message": message, "codexErrorInfo": info})
}

fn keep<T>(list: &mut VecDeque<T>, entry: T, max: usize) {
    list.push_back(entry);
    while list.len() > max {
        list.pop_front();
    }
}

/// Roughly the memory a frame takes.
fn weight(value: &Value) -> usize {
    match value {
        Value::String(s) => 24 + s.len(),
        Value::Array(items) => 24 + items.iter().map(weight).sum::<usize>(),
        Value::Object(map) => map.iter().map(|(k, v)| 32 + k.len() + weight(v)).sum(),
        _ => 16,
    }
}

/// Streamed text that the item's `item/completed` repeats.
fn is_delta(method: &str) -> bool {
    method.starts_with("item/") && (method.ends_with("Delta") || method.ends_with("/delta"))
}

impl<E: Env> Mapper<E> {
    /// A call takes the thread: turns Codex starts on it from now on are the call's.
    pub fn begin_voice(&mut self, native: &str) {
        self.voice.native = Some(native.to_owned());
        self.voice.live = true;
    }

    /// The call ended. A turn it had accepted keeps running.
    pub fn end_voice(&mut self) {
        self.voice.live = false;
    }

    /// Whether a turn, by its native or provider id, came from a voice call: running, ended, or
    /// kept for its commands.
    pub fn is_voice_turn(&self, id: &str) -> bool {
        let named = |turn: &super::Turn| turn.native_turn_id == id || turn.provider_turn_id == id;
        self.turns
            .values()
            .chain(self.settled.iter().map(|settled| &settled.turn))
            .any(|turn| turn.voice && (named(turn) || turn.continues.iter().any(|c| c == id)))
            || self
                .voice
                .runs
                .iter()
                .any(|(turn, _)| turn == id || ids::provider_turn_id(DRIVER, turn) == id)
    }

    /// Whether a voice turn still waits for its run.
    pub fn voice_turn_waits(&self) -> bool {
        !self.voice.parked.is_empty()
    }

    /// Whether Codex accepted words of a call and has not started on them.
    pub fn voice_work_waits(&self) -> bool {
        self.voice.accepted.iter().any(|a| a.waits)
    }

    /// Nothing waits for accepted words any more. A turn that comes after all still shows.
    pub fn forget_voice_work(&mut self) {
        for accepted in &mut self.voice.accepted {
            accepted.waits = false;
        }
    }

    /// Stop: the turns Codex still starts for accepted words are stopped and show nothing.
    pub fn cancel_voice_work(&mut self) {
        for accepted in self.voice.accepted.iter_mut().filter(|a| a.waits) {
            accepted.waits = false;
            keep(
                &mut self.voice.cancelled,
                accepted.turn.clone(),
                MAX_ACCEPTED,
            );
        }
    }

    /// The frame with Codex's own words about a failure replaced, when it is of a voice turn or
    /// of a subagent at work for one. Every reader comes after this.
    pub(super) fn without_provider_text(&self, mut inbound: Inbound) -> Inbound {
        let Inbound::Notification { params, .. } = &mut inbound else {
            return inbound;
        };
        let turn = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        if !turn
            .and_then(|turn| self.turns.get(turn))
            .is_some_and(|turn| turn.voice)
        {
            return inbound;
        }
        for path in ["/error", "/turn/error"] {
            if let Some(error) = params.pointer_mut(path).filter(|e| !e.is_null()) {
                *error = classified(error);
            }
        }
        // Codex's own failure to make the call. What the tool answered is its `result`.
        if let Some(error) = params.pointer_mut("/item/error").filter(|e| !e.is_null()) {
            *error = json!({"message": TOOL_FAILED});
        }
        if let Some(states) = params
            .pointer_mut("/item/agentsStates")
            .and_then(Value::as_object_mut)
        {
            for state in states.values_mut() {
                let answered = matches!(state["status"].as_str(), Some("running" | "completed"));
                if !answered && state["message"].is_string() {
                    state["message"] = Value::Null;
                }
            }
        }
        inbound
    }

    /// Handles the frames of a call and of its parked turns. False: the frame is ordinary.
    pub(super) fn voice_frame(&mut self, inbound: &Inbound, out: &mut Vec<Out>) -> bool {
        let (method, params) = match inbound {
            Inbound::Notification { method, params } | Inbound::Request { method, params, .. } => {
                (method.as_str(), params)
            }
            Inbound::Response { .. } | Inbound::Invalid(_) => return false,
        };
        let thread = params["threadId"].as_str().unwrap_or_default();
        if method.starts_with("thread/realtime/") {
            if method == "thread/realtime/item/completed" {
                self.realtime_item(thread, &params["item"], out);
            }
            return true;
        }
        if self.voice.native.as_deref() != Some(thread) {
            // A subagent of a waiting turn waits with it: nobody knows it before the turn shows.
            let parent = self
                .voice
                .parked
                .iter()
                .position(|p| p.children.contains(thread));
            return match parent {
                Some(at) => {
                    self.park_child_frame(at, method, params, inbound, out);
                    true
                }
                None => false,
            };
        }
        let Some(turn) = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str())
        else {
            return false;
        };
        if let Some(at) = self.voice.parked.iter().position(|p| p.turn == turn) {
            self.park_frame(at, method, params, inbound, out);
            return true;
        }
        if method != "turn/started" || self.turns.contains_key(turn) {
            return false;
        }
        if self.ended.iter().any(|t| t == turn) {
            // Repeated after the turn ended: never a new turn.
            return self.voice.run_of(turn).is_some();
        }
        if let Some(at) = self.voice.cancelled.iter().position(|t| t == turn) {
            self.voice.cancelled.remove(at);
            self.stop_unseen_turn(thread, turn, out);
            return true;
        }
        let mut accepted = false;
        for entry in self.voice.accepted.iter_mut().filter(|a| a.turn == turn) {
            entry.waits = false;
            accepted = true;
        }
        // A held goal run continues with the next turn, whoever's words start it.
        let ours = accepted || (self.voice.live && !self.pending_turns.contains_key(thread));
        if !ours || self.goal_run_held(thread) {
            return false;
        }
        self.park(thread.to_owned(), turn.to_owned(), &params["turn"], out);
        true
    }

    fn park(&mut self, thread: String, turn: String, started: &Value, out: &mut Vec<Out>) {
        let Some(row) = self.root_thread(&thread) else {
            return;
        };
        let request = json!({
            "threadId": row["appThreadId"],
            "providerThreadId": row["id"],
            "detail": NOTICE,
            "notification": {
                "source": {"kind": "voice"}, "outcome": "updated", "summary": NOTICE,
            },
            "delivery": VOICE_DELIVERY,
        });
        let request = match conn_contract::from_json(request) {
            Ok(request) if self.voice.parked.len() < MAX_PARKED => request,
            // No run can show this turn, so it must not go on unseen.
            _ => {
                self.stop_abandoned_turn(&thread, &turn, out);
                return;
            }
        };
        let started_at = super::codex_time(&mut self.env, &started["startedAt"]);
        self.voice.parked.push_back(Parked {
            turn,
            started_at,
            frames: Vec::new(),
            children: HashSet::new(),
            bytes: 0,
            overflow: false,
            ended: false,
            gone: None,
        });
        out.push(Out::Event(
            conn_provider::ProviderEvent::ContinuationRequested(request),
        ));
    }

    fn park_frame(
        &mut self,
        at: usize,
        method: &str,
        params: &Value,
        frame: &Inbound,
        out: &mut Vec<Out>,
    ) {
        let Some(parked) = self.voice.parked.get_mut(at) else {
            return;
        };
        if parked.ended || method == "turn/started" || is_delta(method) {
            return;
        }
        parked.ended = method == "turn/completed";
        let ends = parked.ended;
        self.hold_frame(at, ends, params, frame, out);
    }

    /// A subagent may work on after the waiting turn ended.
    fn park_child_frame(
        &mut self,
        at: usize,
        method: &str,
        params: &Value,
        frame: &Inbound,
        out: &mut Vec<Out>,
    ) {
        if !is_delta(method) {
            self.hold_frame(at, method == "turn/completed", params, frame, out);
        }
    }

    /// `ends`: the end of a turn is held whatever the bounds, one per turn.
    fn hold_frame(
        &mut self,
        at: usize,
        ends: bool,
        params: &Value,
        frame: &Inbound,
        out: &mut Vec<Out>,
    ) {
        let native = self.voice.native.clone().unwrap_or_default();
        let Some(parked) = self.voice.parked.get_mut(at) else {
            return;
        };
        let bytes = parked.bytes + weight(params);
        let full = parked.frames.len() >= MAX_PARKED_FRAMES || bytes > MAX_PARKED_BYTES;
        if parked.overflow || full {
            if !parked.overflow {
                parked.overflow = true;
                if !parked.ended {
                    out.push(Out::InterruptAbandoned {
                        thread: native,
                        turn: parked.turn.clone(),
                    });
                }
            }
            if !ends || parked.frames.len() >= 2 * MAX_PARKED_FRAMES {
                return;
            }
        }
        parked.children.extend(named_children(params));
        parked.bytes = bytes;
        parked.frames.push(frame.clone());
    }

    /// The run asked for by [`Self::park`] starts: the oldest parked turn becomes its turn and
    /// its frames play. `None` when no turn waits.
    pub fn adopt_voice_turn(&mut self, native: &str, input: &TurnInput) -> Option<Vec<Out>> {
        if self.voice.native.as_deref() != Some(native) {
            return None;
        }
        let parked = self.voice.parked.pop_front()?;
        let mut out = Vec::new();
        self.begin_turn(native, input);
        let mut pending = self.pending_turns.remove(native)?;
        pending.voice = true;
        let run = pending.run_id.clone();
        self.register(native, &parked.turn, pending, parked.started_at, &mut out);
        if parked.overflow
            && let Some(turn) = self.turns.get_mut(&parked.turn)
        {
            turn.fails_with = Some(OVERFLOW.to_owned());
        }
        keep(
            &mut self.voice.runs,
            (parked.turn.clone(), run),
            MAX_ACCEPTED,
        );
        self.link_speech(native, &mut out);
        for frame in parked.frames {
            out.extend(self.handle(frame));
        }
        if let Some((expected, detail)) = parked.gone {
            self.end_with_process(&parked.turn, expected, &detail, &mut out);
        }
        Some(out)
    }

    /// No run will show the waiting turns: they are stopped, and none of their frames show.
    pub fn drop_voice_turns(&mut self) -> Vec<Out> {
        let mut out = Vec::new();
        let native = self.voice.native.clone().unwrap_or_default();
        for parked in std::mem::take(&mut self.voice.parked) {
            if parked.ended || parked.gone.is_some() {
                continue;
            }
            self.stop_unseen_turn(&native, &parked.turn, &mut out);
        }
        out
    }

    /// Stops a turn no run shows. The next start waits for its end, as for a start that Stop
    /// abandoned.
    fn stop_unseen_turn(&mut self, native: &str, turn: &str, out: &mut Vec<Out>) {
        self.abandoned_seq = self.abandoned_seq.wrapping_add(1);
        self.abandoned = Some(AbandonedStart {
            id: self.abandoned_seq,
            native_thread_id: native.to_owned(),
            native_turn_id: Some(turn.to_owned()),
        });
        self.stop_abandoned_turn(native, turn, out);
    }

    /// The app-server or the session is gone: a parked turn ends once its run shows it.
    pub(super) fn lose_voice_turns(&mut self, expected: bool, detail: &str) {
        self.voice.live = false;
        self.forget_voice_work();
        for parked in self.voice.parked.iter_mut().filter(|p| !p.ended) {
            parked
                .gone
                .get_or_insert_with(|| (expected, detail.to_owned()));
        }
    }

    pub(super) fn waiting_voice_turns(&self) -> impl Iterator<Item = (String, String)> + '_ {
        let native = self.voice.native.clone().unwrap_or_default();
        self.voice
            .parked
            .iter()
            .filter(|p| !p.ended)
            .map(move |p| (native.clone(), p.turn.clone()))
    }

    fn realtime_item(&mut self, thread: &str, item: &Value, out: &mut Vec<Out>) {
        match item["type"].as_str() {
            Some("transcriptSegment") => self.segment(thread, item, out),
            Some("turnInputAccepted") if self.voice.native.as_deref() == Some(thread) => {
                // Codex 0.180.0's schema names these in snake case, unlike the item's own ids.
                let field =
                    |snake: &str, camel: &str| item.get(snake).or_else(|| item.get(camel)).cloned();
                let turn = field("turn_id", "turnId");
                let Some(turn) = turn.as_ref().and_then(Value::as_str) else {
                    return;
                };
                let session = item["realtimeSessionId"].as_str().unwrap_or_default();
                let sources = field("source_event_ids", "sourceEventIds");
                let sources: Vec<String> = sources
                    .as_ref()
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|id| Some(speech_key(thread, session, id.as_str()?)))
                    .take(MAX_SPOKEN)
                    .collect();
                let started = self.turns.contains_key(turn)
                    || self.ended.iter().any(|t| t == turn)
                    || self.voice.run_of(turn).is_some()
                    || self.voice.cancelled.iter().any(|t| t == turn)
                    || self.voice.parked.iter().any(|p| p.turn == turn);
                keep(
                    &mut self.voice.accepted,
                    Accepted {
                        turn: turn.to_owned(),
                        sources,
                        waits: !started,
                    },
                    MAX_ACCEPTED,
                );
                // Accepted into a turn that already has its run (`mode: steer`).
                if let Some(run) = self.turns.get(turn).and_then(|t| t.run_id.clone())
                    && self.voice.run_of(turn).is_none()
                {
                    keep(&mut self.voice.runs, (turn.to_owned(), run), MAX_ACCEPTED);
                }
                self.link_speech(thread, out);
            }
            _ => {}
        }
    }

    /// One committed utterance. It counts also after the call closed: Codex commits the last
    /// words while it tears the call down.
    fn segment(&mut self, thread: &str, item: &Value, out: &mut Vec<Out>) {
        let user = match item["role"].as_str() {
            Some("user") => true,
            Some("assistant") => false,
            _ => return,
        };
        let (Some(id), Some(session), Some(text)) = (
            item["id"].as_str(),
            item["realtimeSessionId"].as_str(),
            item["text"].as_str(),
        ) else {
            return;
        };
        if text.trim().is_empty() || self.root_thread(thread).is_none() {
            return;
        }
        let key = ids::join_id("voice", &["thread", thread, "session", session, "item", id]);
        if self.voice.spoken.iter().any(|s| s.key == key) {
            return;
        }
        let run = self.voice.run_for(&key);
        let spoken = Spoken {
            item: id.to_owned(),
            key,
            user,
            text: text.to_owned(),
            at: ms_time(&mut self.env, &item["observedAtMs"]),
            linked: run.is_some(),
        };
        self.show(thread, &spoken, run.as_deref(), out);
        keep(&mut self.voice.spoken, spoken, MAX_SPOKEN);
        // At least the newest stays, so a repeated frame is still recognized.
        while self.voice.spoken.len() > 1
            && self
                .voice
                .spoken
                .iter()
                .map(|s| s.text.len())
                .sum::<usize>()
                > MAX_SPOKEN_BYTES
        {
            self.voice.spoken.pop_front();
        }
    }

    /// Gives the segments a turn answers the turn's run.
    fn link_speech(&mut self, thread: &str, out: &mut Vec<Out>) {
        let mut spoken = std::mem::take(&mut self.voice.spoken);
        for segment in spoken.iter_mut().filter(|s| !s.linked) {
            if let Some(run) = self.voice.run_for(&segment.key) {
                segment.linked = true;
                self.show(thread, segment, Some(&run), out);
            }
        }
        self.voice.spoken = spoken;
    }

    fn show(&mut self, thread: &str, spoken: &Spoken, run: Option<&str>, out: &mut Vec<Out>) {
        let now = self.env.now();
        let Some(row) = self.root_thread(thread) else {
            return;
        };
        let message_id = ids::message_from_item(DRIVER, &spoken.key);
        let (role, by, kind) = if spoken.user {
            ("user", "user", "user_message")
        } else {
            ("assistant", "agent", "assistant_message")
        };
        let message = json!({
            "createdBy": by, "creationSource": "provider", "id": message_id,
            "threadId": row["appThreadId"], "runId": run, "nodeId": null, "role": role,
            "text": spoken.text, "attachments": [], "streaming": false,
            "createdAt": spoken.at, "updatedAt": now,
        });
        let mut item = json!({
            "id": ids::turn_item_from_item(DRIVER, &spoken.key),
            "threadId": row["appThreadId"], "runId": run, "nodeId": null,
            "providerThreadId": row["id"], "providerTurnId": null,
            "nativeItemRef": ref_strong(&spoken.item), "parentItemId": null, "ordinal": 0,
            "status": "completed", "title": null, "startedAt": spoken.at,
            "completedAt": spoken.at, "updatedAt": now, "type": kind,
            "messageId": message_id, "text": spoken.text,
        });
        if spoken.user {
            item["createdBy"] = json!(by);
            item["creationSource"] = json!("provider");
            item["inputIntent"] = json!("turn_start");
            item["attachments"] = json!([]);
        } else {
            item["streaming"] = json!(false);
        }
        push_event(out, json!({"type": "speech.message", "message": message}));
        push_event(out, json!({"type": "speech.item", "turnItem": item}));
    }
}
