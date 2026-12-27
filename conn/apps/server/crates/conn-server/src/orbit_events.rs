//! Thread and turn events for a sidecar on the same host (Orbit's agent), derived from the
//! shell stream (`orchestration.subscribeShell`). `GET /api/orbit/events` (`routes/orbit.rs`)
//! sends them as server-sent events; the contract is in `docs/orbit-sidecar.md`.
//!
//! - The rules for "waiting for input", "finished" and "failed" are the attention rules
//!   (`conn_engine::shell_need`), so a sidecar sees the same moments iOS push does. Snooze and
//!   "the user opened the thread" do not apply: they are about a person, not a task.
//! - A tracker lives for one connection and holds one small entry per live thread. A
//!   reconnecting reader gets each thread's current state again, marked `initial`; event IDs
//!   are stable (`<thread>:<type>:<run or request>`), so the reader drops repeats by ID.
//! - Events carry IDs, kinds, times and error classes, never message text, titles, error
//!   messages or paths.

use std::collections::HashMap;

use conn_contract::attention::ConnAttentionKind;
use conn_hub_api::contract::turn_failure::TurnFailureReason;
use serde_json::{Map, Value, json};

/// The versions of this event contract. A change to an event's shape raises it; an optional field a
/// reader may miss (`errorReason`) does not, as a reader drops every event of a version it does not know.
pub const EVENTS_VERSION: u32 = 1;

/// What the tracker last said about one thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Seen {
    /// The run a `turn_started` was sent for.
    started: Option<String>,
    /// The requests a `waiting_for_input` is open for, in the order they were announced.
    waiting: Vec<String>,
    /// The ID of the last end event (`turn_finished`, `turn_failed`, `turn_interrupted`).
    ended: Option<String>,
}

/// Derives events from shell rows. One per connection.
#[derive(Debug, Default)]
pub struct Tracker {
    threads: HashMap<String, Seen>,
}

fn text<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row.get(field).and_then(Value::as_str)
}

/// A request the thread waits on, as a `waiting_for_input` names it.
struct OpenRequest {
    id: String,
    kind: ConnAttentionKind,
    at: Option<String>,
}

/// Every request a shell row waits on, by the attention rules' kinds: a `user_input` request
/// (a waiting secret shows as one) is `input`, an `auth_refresh` is left out, any other kind
/// is an `approval`. The engine lists them all in `openRequests`, the hidden ones too. A row
/// stored before that field existed names only the request it shows.
fn open_requests(row: &Value) -> Vec<OpenRequest> {
    if let Some(open) = row.get("openRequests").and_then(Value::as_array) {
        return open
            .iter()
            .filter_map(|request| {
                let kind = match text(request, "kind")? {
                    "user_input" => ConnAttentionKind::Input,
                    "auth_refresh" => return None,
                    _ => ConnAttentionKind::Approval,
                };
                Some(OpenRequest {
                    id: text(request, "id")?.to_owned(),
                    kind,
                    at: text(request, "createdAt").map(str::to_owned),
                })
            })
            .collect();
    }
    match conn_engine::shell_need(row) {
        Some((kind @ (ConnAttentionKind::Approval | ConnAttentionKind::Input), Some(id), _)) => {
            vec![OpenRequest {
                id,
                kind,
                at: text(&row["pendingRuntimeRequest"], "createdAt").map(str::to_owned),
            }]
        }
        _ => Vec::new(),
    }
}

/// A thread a task's agent runs in: not a provider subagent or a side chat, not archived or
/// deleted. Delegated threads count; they carry `delegated: true`.
fn followed(row: &Value) -> bool {
    let lineage = &row["lineage"];
    lineage["relationshipToParent"] != "subagent"
        && lineage["sideChat"] != true
        && row["archivedAt"].is_null()
        && row["deletedAt"].is_null()
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many threads the tracker holds; for the tests.
    pub fn len(&self) -> usize {
        self.threads.len()
    }

    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
    }

    /// A thread left the shell: forget it.
    pub fn removed(&mut self, thread_id: &str) {
        self.threads.remove(thread_id);
    }

    /// The events one shell row causes. `initial` marks the state a new connection starts
    /// from.
    pub fn observe(&mut self, row: &Value, initial: bool, now: &str) -> Vec<Value> {
        let Some(thread_id) = text(row, "id") else {
            return Vec::new();
        };
        if !followed(row) {
            self.threads.remove(thread_id);
            return Vec::new();
        }
        let seen = self.threads.entry(thread_id.to_owned()).or_default();
        let mut events = Vec::new();
        let base = |kind: &str, subject: &str, at: Option<&str>| {
            let mut event = Map::new();
            event.insert("version".into(), json!(EVENTS_VERSION));
            event.insert(
                "eventId".into(),
                json!(format!("{thread_id}:{kind}:{subject}")),
            );
            event.insert("type".into(), json!(kind));
            event.insert("threadId".into(), json!(thread_id));
            event.insert("projectId".into(), row["projectId"].clone());
            event.insert(
                "delegated".into(),
                json!(row.get("delegatedFrom").is_some_and(|d| !d.is_null())),
            );
            event.insert("occurredAt".into(), json!(at.unwrap_or(now)));
            event.insert("initial".into(), json!(initial));
            event
        };

        // A missing or blank run is no run: nothing names it until the shell knows it.
        let run = text(row, "latestRunId").filter(|run| !run.trim().is_empty());
        let status = text(row, "status").unwrap_or("idle");
        if let Some(run) = run
            && matches!(status, "starting" | "running" | "waiting")
            && seen.started.as_deref() != Some(run)
        {
            let mut event = base("turn_started", run, text(row, "latestRunStartedAt"));
            event.insert("runId".into(), json!(run));
            events.push(Value::Object(event));
            seen.started = Some(run.to_owned());
        }

        // Every open request on its own: one wait when it opens, one resolution when it is
        // answered or dropped. Which request the shell shows does not matter. A wait names its
        // run, so a request opened before the shell knows the run is announced once it does.
        let open = open_requests(row);
        for previous in std::mem::take(&mut seen.waiting) {
            if open.iter().any(|request| request.id == previous) {
                seen.waiting.push(previous);
                continue;
            }
            let mut event = base("input_resolved", &previous, None);
            event.insert("requestId".into(), json!(previous));
            events.push(Value::Object(event));
        }
        for request in open {
            let Some(run) = run else { break };
            if seen.waiting.contains(&request.id) {
                continue;
            }
            let mut event = base("waiting_for_input", &request.id, request.at.as_deref());
            event.insert("kind".into(), json!(request.kind.as_str()));
            event.insert("requestId".into(), json!(request.id));
            event.insert("runId".into(), json!(run));
            events.push(Value::Object(event));
            seen.waiting.push(request.id);
        }

        if let Some((
            kind @ (ConnAttentionKind::TurnFinished | ConnAttentionKind::TurnFailed),
            _,
            run,
        )) = conn_engine::shell_need(row)
        {
            let name = kind.as_str();
            let id = format!("{thread_id}:{name}:{run}");
            if seen.ended.as_deref() != Some(id.as_str()) {
                let mut event = base(name, &run, text(row, "latestRunCompletedAt"));
                event.insert("runId".into(), json!(run));
                if kind == ConnAttentionKind::TurnFailed {
                    event.insert("errorClass".into(), row["lastErrorClass"].clone());
                    event.insert("errorCode".into(), row["lastErrorCode"].clone());
                    // A row stored before the field existed has no reason: it stays unknown.
                    let reason = text(row, "lastErrorReason").map(TurnFailureReason::parse);
                    event.insert("errorReason".into(), json!(reason.unwrap_or_default()));
                }
                events.push(Value::Object(event));
                seen.ended = Some(id);
            }
        }

        // A stopped run that had started: the attention rules raise nothing for it, but a
        // task must know its turn ended.
        if let Some(run) = run
            && matches!(status, "interrupted" | "cancelled")
            && !row["latestRunStartedAt"].is_null()
        {
            let id = format!("{thread_id}:turn_interrupted:{run}");
            if seen.ended.as_deref() != Some(id.as_str()) {
                let mut event = base("turn_interrupted", run, text(row, "latestRunCompletedAt"));
                event.insert("runId".into(), json!(run));
                events.push(Value::Object(event));
                seen.ended = Some(id);
            }
        }
        events
    }
}

/// One server-sent event: `id`, `event` and a one-line JSON `data`.
pub fn sse_frame(event: &Value) -> String {
    let id = event["eventId"].as_str().unwrap_or_default();
    let kind = event["type"].as_str().unwrap_or("message");
    // `serde_json` never writes a raw newline into compact JSON.
    let data = serde_json::to_string(event).unwrap_or_else(|_| "{}".to_owned());
    format!("id: {id}\nevent: {kind}\ndata: {data}\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-12-07T10:00:00.000Z";

    fn row(status: &str, run: Option<&str>) -> Value {
        json!({
            "id": "t1", "projectId": "p1", "title": "Secret plan", "status": status,
            "latestRunId": run, "latestRunStartedAt": run.map(|_| "2026-12-07T09:00:00.000Z"),
            "latestRunCompletedAt": null, "pendingRuntimeRequest": null,
            "lineage": {}, "archivedAt": null, "deletedAt": null, "delegatedFrom": null,
            "lastError": "token sk-live-123 rejected", "lastErrorClass": null,
            "lastErrorCode": null, "pendingBackgroundTasks": [],
        })
    }

    fn types(events: &[Value]) -> Vec<&str> {
        events.iter().filter_map(|e| e["type"].as_str()).collect()
    }

    #[test]
    fn a_turn_starts_asks_resumes_and_finishes() {
        let mut tracker = Tracker::new();
        let running = row("running", Some("r1"));
        let events = tracker.observe(&running, false, NOW);
        assert_eq!(types(&events), ["turn_started"]);
        assert_eq!(events[0]["eventId"], "t1:turn_started:r1");
        assert_eq!(events[0]["occurredAt"], "2026-12-07T09:00:00.000Z");
        assert!(
            tracker.observe(&running, false, NOW).is_empty(),
            "no repeat"
        );

        let q1 = json!({"id": "q1", "kind": "user_input", "createdAt": "2026-12-07T09:01:00.000Z"});
        let a1 = json!({"id": "a1", "kind": "command_approval",
            "createdAt": "2026-12-07T09:02:00.000Z"});
        let mut asking = running.clone();
        asking["pendingRuntimeRequest"] = q1.clone();
        asking["openRequests"] = json!([q1]);
        let events = tracker.observe(&asking, false, NOW);
        assert_eq!(types(&events), ["waiting_for_input"]);
        assert_eq!(events[0]["kind"], "input");
        assert_eq!(events[0]["requestId"], "q1");
        assert_eq!(events[0]["runId"], "r1");
        assert_eq!(events[0]["occurredAt"], "2026-12-07T09:01:00.000Z");

        // The approval shows over the question; the question is still open.
        let mut approval = running.clone();
        approval["pendingRuntimeRequest"] = a1.clone();
        approval["openRequests"] = json!([q1, a1]);
        let events = tracker.observe(&approval, false, NOW);
        assert_eq!(types(&events), ["waiting_for_input"]);
        assert_eq!(events[0]["requestId"], "a1");
        assert_eq!(events[0]["kind"], "approval");

        // The approval is answered: the question shows again and stays open.
        let events = tracker.observe(&asking, false, NOW);
        assert_eq!(types(&events), ["input_resolved"]);
        assert_eq!(events[0]["requestId"], "a1");

        let events = tracker.observe(&running, false, NOW);
        assert_eq!(types(&events), ["input_resolved"]);
        assert_eq!(events[0]["requestId"], "q1");

        let mut done = row("completed", Some("r1"));
        done["latestRunCompletedAt"] = json!("2026-12-07T09:05:00.000Z");
        let events = tracker.observe(&done, false, NOW);
        assert_eq!(types(&events), ["turn_finished"]);
        assert_eq!(events[0]["occurredAt"], "2026-12-07T09:05:00.000Z");
        assert!(tracker.observe(&done, false, NOW).is_empty());

        // The next turn starts and fails.
        tracker.observe(&row("running", Some("r2")), false, NOW);
        let mut failed = row("failed", Some("r2"));
        failed["lastErrorClass"] = json!("provider_error");
        failed["lastErrorCode"] = json!("overloaded");
        failed["lastErrorReason"] = json!("server_error");
        let events = tracker.observe(&failed, false, NOW);
        assert_eq!(types(&events), ["turn_failed"]);
        assert_eq!(events[0]["errorClass"], "provider_error");
        assert_eq!(events[0]["errorCode"], "overloaded");
        assert_eq!(events[0]["errorReason"], "server_error");
    }

    /// `turn_failure_roundtrip`: a new connection reads the same typed reason from the stored row, and a row from
    /// before the field, or with a value this build does not know, is unknown.
    #[test]
    fn turn_failure_roundtrip_survives_a_reload_and_an_older_row() {
        let mut failed = row("failed", Some("r1"));
        failed["lastErrorClass"] = json!("provider_error");
        for (stored, sent) in [
            (json!("transport_lost"), "transport_lost"),
            (Value::Null, "unknown"),
            (json!("a_later_reason"), "unknown"),
        ] {
            failed["lastErrorReason"] = stored;
            for initial in [false, true] {
                let events = Tracker::new().observe(&failed, initial, NOW);
                assert_eq!(events[0]["errorReason"], sent);
                let wire = serde_json::to_string(&events).unwrap();
                assert!(!wire.contains("sk-live"), "{wire}");
            }
        }
        failed.as_object_mut().unwrap().remove("lastErrorReason");
        let events = Tracker::new().observe(&failed, true, NOW);
        assert_eq!(events[0]["errorReason"], "unknown");
    }

    #[test]
    fn each_open_request_waits_and_resolves_on_its_own() {
        let mut tracker = Tracker::new();
        let running = row("running", Some("r1"));
        tracker.observe(&running, false, NOW);
        let p1 = json!({"id": "p1", "kind": "command", "createdAt": "2026-12-07T09:01:00.000Z"});
        let q1 = json!({"id": "q1", "kind": "user_input", "createdAt": "2026-12-07T09:02:00.000Z"});
        let auth = json!({"id": "x1", "kind": "auth_refresh", "createdAt": NOW});
        let mut both = running.clone();
        both["pendingRuntimeRequest"] = p1.clone();
        both["openRequests"] = json!([p1, q1, auth]);
        let events = tracker.observe(&both, false, NOW);
        assert_eq!(types(&events), ["waiting_for_input", "waiting_for_input"]);
        assert_eq!(events[0]["requestId"], "p1");
        assert_eq!(events[1]["requestId"], "q1");
        assert_eq!(events[1]["occurredAt"], "2026-12-07T09:02:00.000Z");
        assert!(tracker.observe(&both, false, NOW).is_empty(), "no repeat");

        // The hidden question is answered; the row still shows the approval.
        let mut hidden_answered = both.clone();
        hidden_answered["openRequests"] = json!([p1]);
        let events = tracker.observe(&hidden_answered, false, NOW);
        assert_eq!(types(&events), ["input_resolved"]);
        assert_eq!(events[0]["requestId"], "q1");
        assert!(tracker.observe(&hidden_answered, false, NOW).is_empty());
    }

    #[test]
    fn a_wait_without_a_run_is_held_until_the_run_is_known() {
        let q1 = json!({"id": "q1", "kind": "user_input", "createdAt": "2026-12-07T09:01:00.000Z"});
        let a1 = json!({"id": "a1", "kind": "command", "createdAt": "2026-12-07T09:02:00.000Z"});
        for missing in [Value::Null, json!(""), json!("  ")] {
            let mut tracker = Tracker::new();
            let mut unknown = row("running", Some("r1"));
            unknown["latestRunId"] = missing.clone();
            unknown["pendingRuntimeRequest"] = q1.clone();
            unknown["openRequests"] = json!([q1, a1]);
            assert!(
                tracker.observe(&unknown, false, NOW).is_empty(),
                "no start and no wait without a run: {missing}"
            );
            assert!(tracker.observe(&unknown, false, NOW).is_empty());

            // The run becomes known: it starts, and both open requests wait on their own.
            let mut known = unknown.clone();
            known["latestRunId"] = json!("r1");
            let events = tracker.observe(&known, false, NOW);
            assert_eq!(
                types(&events),
                ["turn_started", "waiting_for_input", "waiting_for_input"]
            );
            assert_eq!(events[0]["runId"], "r1");
            assert_eq!(events[1]["requestId"], "q1");
            assert_eq!(events[1]["runId"], "r1");
            assert_eq!(events[2]["requestId"], "a1");
            assert_eq!(events[2]["runId"], "r1");
            assert!(tracker.observe(&known, false, NOW).is_empty(), "no repeat");

            // One resolves on its own; the other stays open.
            let mut one = known.clone();
            one["openRequests"] = json!([a1]);
            let events = tracker.observe(&one, false, NOW);
            assert_eq!(types(&events), ["input_resolved"]);
            assert_eq!(events[0]["requestId"], "q1");
        }
    }

    #[test]
    fn a_request_answered_before_its_run_is_known_says_nothing() {
        let mut tracker = Tracker::new();
        let q1 = json!({"id": "q1", "kind": "user_input"});
        let mut unknown = row("running", None);
        unknown["pendingRuntimeRequest"] = q1.clone();
        unknown["openRequests"] = json!([q1]);
        assert!(tracker.observe(&unknown, false, NOW).is_empty());
        let events = tracker.observe(&row("running", Some("r1")), false, NOW);
        assert_eq!(types(&events), ["turn_started"]);
    }

    #[test]
    fn a_reconnect_replays_open_waits_once_their_run_is_known() {
        let q1 = json!({"id": "q1", "kind": "user_input"});
        let a1 = json!({"id": "a1", "kind": "command"});
        let mut both = row("running", Some("r1"));
        both["pendingRuntimeRequest"] = q1.clone();
        both["openRequests"] = json!([q1, a1]);
        let mut first = Tracker::new();
        assert_eq!(first.observe(&both, false, NOW).len(), 3);

        // A new connection starts from the current state.
        let mut replay = Tracker::new();
        let events = replay.observe(&both, true, NOW);
        assert_eq!(
            types(&events),
            ["turn_started", "waiting_for_input", "waiting_for_input"]
        );
        assert!(events.iter().all(|e| e["initial"] == true));
        assert_eq!(events[1]["eventId"], "t1:waiting_for_input:q1");
        assert_eq!(events[2]["eventId"], "t1:waiting_for_input:a1");
    }

    #[test]
    fn a_row_without_open_requests_falls_back_to_the_shown_request() {
        let mut tracker = Tracker::new();
        let mut asking = row("running", Some("r1"));
        asking["pendingRuntimeRequest"] = json!({"id": "q1", "kind": "user_input"});
        let events = tracker.observe(&asking, true, NOW);
        assert_eq!(types(&events), ["turn_started", "waiting_for_input"]);
        assert_eq!(events[1]["requestId"], "q1");
        let events = tracker.observe(&row("running", Some("r1")), false, NOW);
        assert_eq!(types(&events), ["input_resolved"]);
    }

    #[test]
    fn events_carry_no_text_from_the_thread() {
        let mut tracker = Tracker::new();
        let mut failed = row("failed", Some("r1"));
        failed["lastErrorClass"] = json!("provider_error");
        let events = tracker.observe(&failed, false, NOW);
        let wire = serde_json::to_string(&events).unwrap();
        assert!(!wire.contains("Secret plan"), "{wire}");
        assert!(!wire.contains("sk-live"), "{wire}");
    }

    #[test]
    fn an_interrupted_turn_ends_once_and_a_queued_cancel_says_nothing() {
        let mut tracker = Tracker::new();
        tracker.observe(&row("running", Some("r1")), false, NOW);
        let events = tracker.observe(&row("interrupted", Some("r1")), false, NOW);
        assert_eq!(types(&events), ["turn_interrupted"]);
        assert!(
            tracker
                .observe(&row("interrupted", Some("r1")), false, NOW)
                .is_empty()
        );

        let mut never_started = row("cancelled", Some("r2"));
        never_started["latestRunStartedAt"] = Value::Null;
        assert!(tracker.observe(&never_started, false, NOW).is_empty());
    }

    #[test]
    fn subagents_side_chats_and_archived_threads_are_not_followed() {
        let mut tracker = Tracker::new();
        for (field, value) in [
            ("lineage", json!({"relationshipToParent": "subagent"})),
            ("lineage", json!({"sideChat": true})),
            ("archivedAt", json!(NOW)),
        ] {
            let mut skipped = row("running", Some("r1"));
            skipped[field] = value;
            assert!(tracker.observe(&skipped, false, NOW).is_empty(), "{field}");
        }
        assert!(tracker.is_empty());
        let mut delegated = row("running", Some("r1"));
        delegated["delegatedFrom"] = json!({"threadId": "parent"});
        let events = tracker.observe(&delegated, true, NOW);
        assert_eq!(events[0]["delegated"], true);
        assert_eq!(events[0]["initial"], true);
        tracker.removed("t1");
        assert!(tracker.is_empty());
    }

    #[test]
    fn a_frame_is_one_server_sent_event() {
        let event = json!({"eventId": "t1:turn_started:r1", "type": "turn_started",
            "threadId": "t1", "note": "a\nb"});
        let frame = sse_frame(&event);
        assert!(frame.starts_with("id: t1:turn_started:r1\nevent: turn_started\ndata: {"));
        assert!(frame.ends_with("}\n\n"));
        assert_eq!(frame.matches('\n').count(), 4, "{frame}");
    }
}
