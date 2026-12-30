//! Recorded app-server traffic through the mapper, compared with what `CodexAdapterV2` (TS)
//! emitted for the same recording. No CLI, no network.
//!
//! `testdata/cli/*.ndjson` are the TS test kit's Codex recordings
//! (`apps/server/src/orchestration-v2/testkit/fixtures/<name>/codex_transcript.ndjson`).
//! `testdata/ts/*.json` hold the `startTurn` and `respondToRuntimeRequest` inputs and the
//! `ProviderAdapterV2Event`s the TS adapter produced when the fixture runner replayed the same
//! recording (`CodexReplayFixtures.integration.test.ts`, with the adapter's event stream and
//! calls tapped).
//!
//! The replay drives the mapper from the recording: an outbound `turn/start` begins the next
//! turn, its response registers it, an outbound `turn/interrupt` marks it, an outbound reply
//! answers the newest pending request with the decision TS was given, and every inbound frame
//! goes to the mapper. Outbound replies must equal the recorded frames.
//!
//! Normalized before comparing, both sides decoded through the contract types first:
//! - timestamps the TS harness took from a clock (its TestClock at the epoch, or wall-clock
//!   time on the capture day) become `<now>`; timestamps from Codex stay
//! - the random uuid at the end of runtime request and plan ids becomes `<uuid>`

use conn_contract::from_json;
use conn_provider::{RuntimeRequestResponse, TurnInput};
use conn_provider_support::ids::FixedEnv;
use serde_json::{Value, json};

use crate::mapper::{Mapper, Out};
use crate::protocol::Inbound;

pub(crate) const FIXTURES: &[&str] = &[
    "simple",
    "multi_turn",
    "codex_model_reroute",
    "queued_turn",
    "message_steering",
    "turn_interrupt",
    "turn_interrupt_mid_tool",
    "command_output_streaming",
    "tool_call_workspace_never",
    "tool_call_read_only_on_request",
    "tool_call_restricted_granular",
    "web_search",
    "todo_list",
    "plan_questions",
    "proposed_plan",
    "subagent",
    "subagent_continue",
    "subagent_v2",
    "subagent_v2_approval",
    "subagent_v2_nested",
    "subagent_v2_nested_approval",
];

fn read(path: String) -> String {
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn turn_fixture(name: &str) -> Value {
    serde_json::from_str(&read(format!("testdata/ts/{name}.json"))).unwrap()
}

pub(crate) struct Replay {
    pub events: Vec<Value>,
    pub skipped: Vec<String>,
}

pub(crate) fn replay(name: &str) -> (Replay, Vec<Value>, String) {
    let ts: Value = turn_fixture(name);
    let transcript = read(format!("testdata/cli/{name}.ndjson"));
    let mut mapper = Mapper::new(FixedEnv::default());
    let mut events = Vec::new();
    let mut skipped = Vec::new();
    let mut turn_inputs = ts["startTurn"].as_array().unwrap().iter();
    let mut responses = ts["respond"].as_array().unwrap().iter();
    // Request id of each outbound `turn/start` → native thread id.
    let mut turn_starts: Vec<(u64, String)> = Vec::new();
    let mut pending_requests: Vec<String> = Vec::new();

    let mut take = |outs: Vec<Out>, expected_write: Option<&Value>, pending: &mut Vec<String>| {
        for out in outs {
            match out {
                Out::Event(event) => {
                    let value = serde_json::to_value(&event).unwrap();
                    if value["type"] == "runtime_request.updated"
                        && value["runtimeRequest"]["status"] == "pending"
                    {
                        pending.push(value["runtimeRequest"]["id"].as_str().unwrap().into());
                    }
                    events.push(value);
                }
                Out::Write(line) => {
                    let line: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(Some(&line), expected_write, "{name}: reply differs");
                }
                Out::Skipped(kind) => skipped.push(kind),
                // One mapper sees every frame here; the TS test kit answers child reads
                // itself (`withCodexReplayChildMetadata`) with no model.
                Out::ChildMetadata(_)
                | Out::InterruptChild { .. }
                | Out::InterruptAbandoned { .. }
                | Out::GoalHeld { .. }
                | Out::PauseGoal { .. }
                | Out::StopOrphanGoalTurn { .. } => {}
            }
        }
    };

    for line in transcript.lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        let frame = &entry["frame"];
        match entry["type"].as_str().unwrap() {
            "expect_outbound" => match frame["method"].as_str() {
                Some("turn/start") => {
                    let thread = frame["params"]["threadId"].as_str().unwrap().to_owned();
                    let input: TurnInput = turn_input(turn_inputs.next().unwrap());
                    mapper.begin_turn(&thread, &input);
                    turn_starts.push((frame["id"].as_u64().unwrap(), thread));
                }
                Some("turn/interrupt") => {
                    mapper.mark_interrupting(frame["params"]["turnId"].as_str().unwrap())
                }
                Some(_) => {}
                None => {
                    let request_id = pending_requests.remove(0);
                    let recorded = responses.next().unwrap();
                    let response = RuntimeRequestResponse {
                        request_id: request_id.as_str().into(),
                        decision: from_json(recorded["decision"].clone()).ok(),
                        feedback: None,
                        answers: from_json(recorded["answers"].clone()).ok(),
                    };
                    let outs = mapper.respond(&response).unwrap();
                    take(outs, Some(frame), &mut pending_requests);
                }
            },
            "emit_inbound" => {
                let inbound = Inbound::from_value(frame.clone());
                match &inbound {
                    Inbound::Response {
                        id,
                        result: Ok(result),
                    } => {
                        if let Some(i) = turn_starts.iter().position(|(rid, _)| rid == id) {
                            let (_, thread) = turn_starts.remove(i);
                            let outs = mapper.turn_start_result(&thread, result);
                            take(outs, None, &mut pending_requests);
                        }
                    }
                    Inbound::Response { .. } => {}
                    _ => take(mapper.handle(inbound), None, &mut pending_requests),
                }
            }
            _ => {}
        }
    }
    let expected = ts["events"].as_array().unwrap().clone();
    let captured_on = ts["capturedOn"].as_str().unwrap_or("2026-11-13").to_owned();
    (Replay { events, skipped }, expected, captured_on)
}

/// The TS `startTurn` input as the trait's `TurnInput`.
fn turn_input(v: &Value) -> TurnInput {
    TurnInput {
        context_window: None,
        native_thread_has_turns: None,
        restart_continuation_of_run_id: None,
        app_context: vec![],
        app_thread: from_json(v["appThread"].clone()).unwrap(),
        thread_id: from_json(v["threadId"].clone()).unwrap(),
        run_id: from_json(v["runId"].clone()).unwrap(),
        run_ordinal: v["runOrdinal"].as_u64().unwrap() as u32,
        provider_turn_ordinal: v["providerTurnOrdinal"].as_u64().unwrap() as u32,
        attempt_id: from_json(v["attemptId"].clone()).unwrap(),
        root_node_id: from_json(v["rootNodeId"].clone()).unwrap(),
        provider_thread: from_json(v["providerThread"].clone()).unwrap(),
        message: conn_provider::TurnMessage::user(
            from_json(v["message"]["messageId"].clone()).unwrap(),
            v["message"]["text"].as_str().unwrap().into(),
            vec![],
        ),
        model_selection: from_json(v["modelSelection"].clone()).unwrap(),
        runtime_policy: from_json(v["runtimePolicy"].clone()).unwrap(),
    }
}

/// Both sides through the contract types, then the documented normalizations.
pub(crate) fn normalize(event: &Value, captured_on: &str) -> Value {
    let typed: conn_provider::ProviderEvent = serde_json::from_value(event.clone())
        .unwrap_or_else(|e| panic!("event does not decode: {e}\n{event}"));
    let mut value = serde_json::to_value(typed).unwrap();
    scrub(&mut value, captured_on);
    // A running turn's partial usage is Conn's own: TS sends it only when the turn ends.
    if value["providerTurn"]["status"] == "running"
        && let Some(turn) = value["providerTurn"].as_object_mut()
    {
        turn.remove("turnTokenUsage");
    }
    value
}

fn scrub(value: &mut Value, captured_on: &str) {
    match value {
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if let Value::String(s) = v {
                    if (key.ends_with("At") || key == "updatedAt")
                        && (s.starts_with("1970-") || s.starts_with(&format!("{captured_on}T")))
                    {
                        *s = "<now>".into();
                    } else if (s.starts_with("runtime-request:") || s.starts_with("plan:"))
                        && s.len() > 37
                    {
                        s.replace_range(s.len() - 36.., "<uuid>");
                    } else if s.starts_with("node:runtime-request:")
                        || s.starts_with("turn-item:runtime-request:")
                    {
                        // Derived ids encode the request id, uuid included.
                        if let Some(at) = s.rfind("%3A") {
                            s.replace_range(at + 3.., "<uuid>");
                        }
                    }
                }
                scrub(v, captured_on);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| scrub(v, captured_on)),
        _ => {}
    }
}

fn compare(name: &str) -> usize {
    let (replay, expected, captured_on) = replay(name);
    let ours: Vec<Value> = replay
        .events
        .iter()
        .map(|e| normalize(e, &captured_on))
        .collect();
    let theirs: Vec<Value> = expected
        .iter()
        .map(|e| normalize(e, &captured_on))
        .collect();
    for (i, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        assert_eq!(a, b, "{name}: event {i} differs\nours:   {a}\ntheirs: {b}");
    }
    assert_eq!(
        ours.len(),
        theirs.len(),
        "{name}: {} events, TS emitted {}\nextra: {}",
        ours.len(),
        theirs.len(),
        json!(if ours.len() > theirs.len() {
            &ours[theirs.len()..]
        } else {
            &theirs[ours.len()..]
        })
    );
    ours.len()
}

#[test]
fn every_recording_matches_the_ts_adapter() {
    let mut report = Vec::new();
    for name in FIXTURES {
        let count = compare(name);
        let (replay, _, _) = replay(name);
        let mut skipped = replay.skipped;
        skipped.sort();
        skipped.dedup();
        report.push(format!("{name}: {count} events, skipped {skipped:?}"));
    }
    eprintln!("{}", report.join("\n"));
}

#[test]
fn replies_carry_the_users_answers() {
    let (replay, _, _) = replay("plan_questions");
    assert!(
        replay
            .events
            .iter()
            .any(|e| e["type"] == "runtime_request.updated"
                && e["runtimeRequest"]["kind"] == "user_input")
    );
}

#[test]
fn a_frame_that_beats_the_turn_start_answer_registers_the_turn() {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &input);
    let completed = json!({"method": "turn/completed", "params": {"threadId": "th",
        "turn": {"id": "tu", "status": "completed", "completedAt": 3}}});
    let outs = mapper.handle(Inbound::from_value(completed));
    let kinds: Vec<Value> = outs
        .iter()
        .filter_map(|o| match o {
            Out::Event(e) => Some(serde_json::to_value(e).unwrap()["type"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        [
            json!("provider_turn.updated"),
            json!("provider_turn.updated"),
            json!("turn.terminal")
        ]
    );
    // The late answer then changes nothing.
    assert!(
        mapper
            .turn_start_result("th", &json!({"turn": {"id": "tu"}}))
            .is_empty()
    );
}

#[test]
fn a_resumed_threads_old_token_usage_does_not_bind_the_new_turn() {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &input);
    let stale = json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "th",
        "turnId": "old", "tokenUsage": {"total": {"totalTokens": 5}, "last": {"totalTokens": 5}}}});
    assert!(mapper.handle(Inbound::from_value(stale)).is_empty());
    let outs = mapper.turn_start_result("th", &json!({"turn": {"id": "new", "startedAt": null}}));
    assert!(!outs.is_empty());
    assert_eq!(mapper.native_turn(&ids_for(&outs)), Some("new".to_owned()));
}

/// The context size the thread keeps for its model stands over the one Codex reports.
#[test]
fn a_turns_usage_shows_the_context_size_the_thread_keeps() {
    let ts: Value = turn_fixture("simple");
    for (kept, shown) in [(Some(272_000), 272_000), (None, 258_400)] {
        let mut input = turn_input(&ts["startTurn"][0]);
        input.context_window = kept;
        let mut mapper = Mapper::new(FixedEnv::default());
        mapper.begin_turn("th", &input);
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
        let outs = mapper.handle(Inbound::from_value(
            json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "th",
                "turnId": "tu", "tokenUsage": {"total": {"totalTokens": 5},
                    "last": {"totalTokens": 5}, "modelContextWindow": 258_400}}}),
        ));
        let shown_now = outs.iter().find_map(|out| match out {
            Out::Event(event) => serde_json::to_value(event).unwrap()["providerTurn"]["tokenUsage"]
                ["maxTokens"]
                .as_u64(),
            _ => None,
        });
        assert_eq!(shown_now, Some(shown), "{kept:?}");
    }
}

/// The provider turn id of the first `provider_turn.updated` in `outs`.
fn ids_for(outs: &[Out]) -> String {
    outs.iter()
        .find_map(|o| match o {
            Out::Event(e) => serde_json::to_value(e).unwrap()["providerTurn"]["id"]
                .as_str()
                .map(str::to_owned),
            _ => None,
        })
        .unwrap()
}

#[test]
fn a_request_codex_resolved_itself_gets_no_late_answer() {
    let ts: Value = turn_fixture("simple");
    let mut start = ts["startTurn"][0].clone();
    start["runtimePolicy"]["runtimeMode"] = json!("approval-required");
    let input = turn_input(&start);
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let request = json!({"method": "item/commandExecution/requestApproval", "id": 0,
        "params": {"threadId": "th", "turnId": "tu", "itemId": "c1", "command": "ls"}});
    let outs = mapper.handle(Inbound::from_value(request));
    let id = outs
        .iter()
        .find_map(|o| match o {
            Out::Event(e) => {
                let v = serde_json::to_value(e).unwrap();
                (v["type"] == "runtime_request.updated")
                    .then(|| v["runtimeRequest"]["id"].as_str().unwrap().to_owned())
            }
            _ => None,
        })
        .unwrap();
    let resolved =
        json!({"method": "serverRequest/resolved", "params": {"threadId": "th", "requestId": 0}});
    mapper.handle(Inbound::from_value(resolved));
    let answer = RuntimeRequestResponse {
        request_id: id.as_str().into(),
        decision: from_json(json!("accept")).ok(),
        feedback: None,
        answers: None,
    };
    assert!(mapper.respond(&answer).is_err());
}

/// A question with an empty id shows as `question-<n>`; the answer goes back under Codex's own
/// id (`nativeQuestionIds` in upstream's CodexAdapterV2). A padded id shows trimmed.
#[test]
fn answers_go_back_under_codexs_own_question_ids() {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let request = json!({"method": "item/tool/requestUserInput", "id": 7,
        "params": {"threadId": "th", "turnId": "tu", "itemId": "q", "questions": [
            {"id": "", "header": "H", "question": "Q1", "options": []},
            {"id": " pad ", "header": "H", "question": "Q2", "options": []},
            {"id": "plain", "header": "H", "question": "Q3", "options": []}]}});
    let outs = mapper.handle(Inbound::from_value(request));
    let event = |kind: &str, key: &str| {
        outs.iter()
            .find_map(|o| match o {
                Out::Event(e) => {
                    let v = serde_json::to_value(e).unwrap();
                    (v["type"] == kind).then(|| v[key].clone())
                }
                _ => None,
            })
            .unwrap()
    };
    let request = event("runtime_request.updated", "runtimeRequest");
    let item = event("turn_item.updated", "turnItem");
    let shown: Vec<&str> = item["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["id"].as_str().unwrap())
        .collect();
    assert_eq!(shown, ["question-1", "pad", "plain"], "ids the client sees");
    let answer = RuntimeRequestResponse {
        request_id: request["id"].as_str().unwrap().into(),
        decision: None,
        feedback: None,
        answers: from_json(json!({"question-1": "a", "pad": "b", "plain": "c", "other": "d"})).ok(),
    };
    let outs = mapper.respond(&answer).unwrap();
    let reply: Value = outs
        .iter()
        .find_map(|o| match o {
            Out::Write(line) => serde_json::from_str(line).ok(),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        reply["result"]["answers"],
        json!({"": {"answers": ["a"]}, " pad ": {"answers": ["b"]}, "plain": {"answers": ["c"]}}),
        "answers keyed by Codex's ids; unknown ids dropped"
    );
}

/// Hundreds of turns of every kind leave the mapper's collections at a fixed size: messages,
/// reasoning, plans, commands, approvals, usage, interrupts and failures.
#[test]
fn mapper_state_stays_bounded_over_many_turns() {
    let ts: Value = turn_fixture("simple");
    let mut start = ts["startTurn"][0].clone();
    start["runtimePolicy"]["runtimeMode"] = json!("approval-required");
    let input = turn_input(&start);
    let mut mapper = Mapper::new(FixedEnv::default());
    let mut sizes = Vec::new();
    for round in 0..300 {
        let turn = format!("tu{round}");
        mapper.begin_turn("th", &input);
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": turn, "startedAt": null}}));
        let frames = [
            json!({"method": "item/started", "params": {"threadId": "th", "turnId": turn,
                "item": {"type": "agentMessage", "id": format!("m{round}"), "text": "", "phase": "final_answer"}}}),
            json!({"method": "item/agentMessage/delta", "params": {"threadId": "th", "turnId": turn,
                "itemId": format!("m{round}"), "delta": "hi"}}),
            json!({"method": "item/reasoning/summaryTextDelta", "params": {"threadId": "th", "turnId": turn,
                "itemId": format!("r{round}"), "delta": "think", "summaryIndex": 0}}),
            json!({"method": "item/plan/delta", "params": {"threadId": "th", "turnId": turn,
                "itemId": format!("p{round}"), "delta": "plan"}}),
            json!({"method": "item/started", "params": {"threadId": "th", "turnId": turn,
                "item": {"type": "commandExecution", "id": format!("c{round}"), "command": "ls", "processId": "9", "status": "inProgress"}}}),
            json!({"method": "item/commandExecution/requestApproval", "id": round,
                "params": {"threadId": "th", "turnId": turn, "itemId": format!("c{round}"), "command": "ls"}}),
            json!({"method": "serverRequest/resolved", "params": {"threadId": "th", "requestId": round}}),
            json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "th", "turnId": turn,
                "tokenUsage": {"total": {"totalTokens": round}, "last": {"totalTokens": 1}}}}),
            json!({"method": "model/rerouted", "params": {"threadId": "th", "turnId": turn, "toModel": "x"}}),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": turn,
                "item": {"type": "agentMessage", "id": format!("m{round}"), "text": "hi", "phase": "final_answer"}}}),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": turn,
                "item": {"type": "plan", "id": format!("p{round}"), "text": "plan"}}}),
        ];
        for frame in frames {
            let _ = mapper.handle(Inbound::from_value(frame));
        }
        // A subagent each round (it runs a turn and ends), and a child turn of a thread no
        // frame ever names.
        let child = format!("child{round}");
        let child_frames = [
            json!({"method": "item/started", "params": {"threadId": "th", "turnId": turn,
                "item": {"type": "subAgentActivity", "id": format!("a{round}"), "kind": "started",
                    "agentThreadId": child, "agentPath": "/root/x"}}}),
            json!({"method": "turn/started", "params": {"threadId": child,
                "turn": {"id": format!("ct{round}"), "status": "inProgress", "startedAt": 1}}}),
            json!({"method": "turn/completed", "params": {"threadId": child,
                "turn": {"id": format!("ct{round}"), "status": "completed", "completedAt": 2}}}),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": turn,
                "item": {"type": "subAgentActivity", "id": format!("d{round}"), "kind": "completed",
                    "agentThreadId": child, "agentPath": "/root/x"}}}),
            json!({"method": "turn/started", "params": {"threadId": format!("stray{round}"),
                "turn": {"id": format!("st{round}"), "status": "inProgress", "startedAt": 1}}}),
        ];
        for frame in child_frames {
            let _ = mapper.handle(Inbound::from_value(frame));
        }
        let _ = mapper.flush(true);
        if round % 3 == 0 {
            mapper.mark_interrupting(&turn);
        }
        let status = ["completed", "interrupted", "failed"][round % 3];
        let done = json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": turn, "status": status, "completedAt": 3}}});
        let _ = mapper.handle(Inbound::from_value(done));
        if round == 100 || round == 299 {
            sizes.push(mapper.state_sizes());
        }
    }
    assert_eq!(
        sizes[0], sizes[1],
        "mapper state grew between turn 100 and 300"
    );
    // Tables keyed by native thread hold the root thread and at most 64 subagents' threads.
    for (name, size) in &sizes[1] {
        assert!(*size <= 65, "{name} holds {size} entries");
    }
    let subagents = sizes[1].iter().find(|(name, _)| *name == "subagents");
    assert_eq!(
        subagents.map(|(_, n)| *n),
        Some(64),
        "settled subagents are forgotten at 64"
    );
}

#[test]
fn a_failed_turns_text_loses_its_secrets() {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let done = json!({"method": "turn/completed", "params": {"threadId": "th", "turn": {"id": "tu",
        "status": "failed", "completedAt": 3,
        "error": {"message": "401 from https://u:p@api.test/v1?key=abc: Authorization: Bearer sk-abcdefghijklmnopqrst"}}}});
    let outs = mapper.handle(Inbound::from_value(done));
    let terminal = outs
        .iter()
        .find_map(|o| match o {
            Out::Event(e) => {
                let v = serde_json::to_value(e).unwrap();
                (v["type"] == "turn.terminal").then_some(v)
            }
            _ => None,
        })
        .unwrap();
    let message = terminal["failure"]["message"].as_str().unwrap();
    assert!(message.contains("https://api.test/v1"), "{message}");
    for secret in ["u:p", "key=abc", "sk-abcdefghijklmnopqrst"] {
        assert!(!message.contains(secret), "{secret} in {message}");
    }
}

/// An MCP elicitation is an approval with the app's name and its persistence choices; the
/// answer goes back as the form's option (`CodexMcpElicitation.ts`). One an approval cannot
/// answer is cancelled at once.
#[test]
fn an_mcp_elicitation_is_an_approval_answered_with_the_forms_option() {
    let mut ts: Value = turn_fixture("simple");
    // Full access answers by itself (below); this turn asks.
    ts["startTurn"][0]["runtimePolicy"]["runtimeMode"] = json!("auto-accept-edits");
    let input = turn_input(&ts["startTurn"][0]);
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let reply_of = |outs: &[Out]| -> Option<Value> {
        outs.iter().find_map(|o| match o {
            Out::Write(line) => serde_json::from_str(line).ok(),
            _ => None,
        })
    };

    let url = json!({"method": "mcpServer/elicitation/request", "id": 3, "params": {
        "threadId": "th", "turnId": "tu", "serverName": "s", "mode": "url",
        "message": "Sign in", "elicitationId": "e1", "url": "https://example.com"}});
    let outs = mapper.handle(Inbound::from_value(url));
    assert_eq!(
        reply_of(&outs).unwrap(),
        json!({"id": 3, "result": {"action": "cancel"}})
    );

    let form = json!({"method": "mcpServer/elicitation/request", "id": 4, "params": {
        "threadId": "th", "turnId": "tu", "serverName": "computer-use", "mode": "form",
        "message": "Allow ChatGPT to use Safari?",
        "_meta": {"persist": ["session"]},
        "requestedSchema": {"type": "object", "properties": {"approval": {"type": "string",
            "enum": ["once", "session"]}}, "required": ["approval"]}}});
    let outs = mapper.handle(Inbound::from_value(form));
    assert!(reply_of(&outs).is_none(), "waits for the user");
    let event = |kind: &str, key: &str| {
        outs.iter()
            .find_map(|o| match o {
                Out::Event(e) => {
                    let v = serde_json::to_value(e).unwrap();
                    (v["type"] == kind).then(|| v[key].clone())
                }
                _ => None,
            })
            .unwrap()
    };
    let item = event("turn_item.updated", "turnItem");
    assert_eq!(item["requestKind"], "mcp-elicitation");
    assert_eq!(item["appName"], "Safari");
    assert_eq!(item["prompt"], "Allow ChatGPT to use Safari?");
    let decisions: Vec<&str> = item["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["decision"].as_str().unwrap())
        .collect();
    assert_eq!(
        decisions,
        ["cancel", "decline", "acceptForSession", "accept"]
    );
    let request = event("runtime_request.updated", "runtimeRequest");
    assert_eq!(
        request["nativeRequestRef"]["nativeId"],
        "mcp-elicitation:computer-use"
    );
    let answer = RuntimeRequestResponse {
        request_id: request["id"].as_str().unwrap().into(),
        decision: from_json(json!("acceptForSession")).ok(),
        feedback: None,
        answers: None,
    };
    let outs = mapper.respond(&answer).unwrap();
    assert_eq!(
        reply_of(&outs).unwrap(),
        json!({"id": 4, "result": {"action": "accept", "_meta": {"persist": "session"},
            "content": {"approval": "session"}}})
    );
}

/// In full access upstream accepts an MCP access prompt without asking (`never` would have rejected
/// it before the client saw it), also one whose turn id is null: it finds the thread's turn.
#[test]
fn full_access_accepts_an_mcp_access_prompt_without_asking() {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    for (id, turn) in [(5, json!("tu")), (6, Value::Null)] {
        let prompt = json!({"method": "mcpServer/elicitation/request", "id": id, "params": {
            "threadId": "th", "turnId": turn, "serverName": "browser", "mode": "form",
            "message": "Allow ChatGPT to use Google Chrome?",
            "requestedSchema": {"type": "object", "properties": {"approval": {"type": "string",
                "enum": ["once", "always"]}}, "required": ["approval"]}}});
        let outs = mapper.handle(Inbound::from_value(prompt));
        let reply: Value = outs
            .iter()
            .find_map(|o| match o {
                Out::Write(line) => serde_json::from_str(line).ok(),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            reply,
            json!({"id": id, "result": {"action": "accept", "content": {"approval": "once"}}})
        );
        assert!(
            !outs.iter().any(|o| matches!(o, Out::Event(_))),
            "no prompt"
        );
    }
}

/// Upstream's Codex adapter never reports a broken thread: every `turn.terminal` it emits says
/// `reusable`, a crash of the app-server included, so the engine never writes the provider
/// thread's `error` status for Codex (`finalProviderThreadStatus`).
#[test]
fn every_codex_turn_end_leaves_the_thread_reusable() {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let terminals = |outs: Vec<Out>| -> Vec<Value> {
        outs.into_iter()
            .filter_map(|o| match o {
                Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
                _ => None,
            })
            .filter(|v| v["type"] == "turn.terminal")
            .collect()
    };
    let mut seen = Vec::new();
    for status in ["completed", "interrupted", "failed"] {
        let mut mapper = Mapper::new(FixedEnv::default());
        mapper.begin_turn("th", &input);
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
        let done = json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": "tu", "status": status, "completedAt": 3}}});
        seen.extend(terminals(mapper.handle(Inbound::from_value(done))));
    }
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    seen.extend(terminals(
        mapper.on_exit(false, "The Codex app-server exited unexpectedly."),
    ));
    assert_eq!(seen.len(), 4);
    for terminal in seen {
        assert_eq!(terminal["threadDisposition"], "reusable", "{terminal}");
    }
}

/// The `continuation.requested` events among `outs`.
fn wakes(outs: &[Out]) -> Vec<Value> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
            _ => None,
        })
        .filter(|e| e["type"] == "continuation.requested")
        .collect()
}

fn feed(mapper: &mut Mapper<FixedEnv>, frames: &[Value]) -> Vec<Out> {
    frames
        .iter()
        .flat_map(|f| mapper.handle(Inbound::from_value(f.clone())))
        .collect()
}

/// A root turn on `th` with command `c1` running.
fn turn_with_command(mapper: &mut Mapper<FixedEnv>) {
    let ts: Value = turn_fixture("simple");
    mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let _ = feed(
        mapper,
        &[
            json!({"method": "item/started", "params": {"threadId": "th", "turnId": "tu",
            "item": {"type": "commandExecution", "id": "c1", "command": "npm test", "processId": "9", "status": "inProgress"}}}),
        ],
    );
}

/// `codexBackgroundCommandDetail` and the command wake: a command that ends after its
/// completed turn shows its late output and end, and asks for one continuation turn.
#[test]
fn a_command_that_ends_after_its_turn_wakes_the_agent_once() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": "tu", "status": "completed", "completedAt": 3}}}),
        ],
    );
    assert!(wakes(&outs).is_empty(), "no wake while the command runs");
    let late = [
        json!({"method": "item/commandExecution/outputDelta", "params": {"threadId": "th", "turnId": "tu",
            "itemId": "c1", "delta": "boom\n"}}),
        json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
            "item": {"type": "commandExecution", "id": "c1", "command": "npm test", "status": "failed",
                "exitCode": 1, "aggregatedOutput": "boom\n"}}}),
    ];
    let outs = feed(&mut mapper, &late);
    let kinds: Vec<String> = outs
        .iter()
        .filter_map(|o| match o {
            Out::Event(e) => Some(
                serde_json::to_value(e).unwrap()["type"]
                    .as_str()?
                    .to_owned(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "command_output.delta",
            "node.updated",
            "turn_item.updated",
            "continuation.requested"
        ]
    );
    let wake = &wakes(&outs)[0];
    assert_eq!(
        wake["detail"],
        "Background command completed (exit 1): npm test\n\nOutput tail:\nboom"
    );
    assert_eq!(wake["delivery"], "message_text");
    assert_eq!(
        wake["notification"],
        json!({"source": {"kind": "command"}, "outcome": "failed",
            "summary": "Command \"npm test\" failed (exit 1)", "detail": "npm test"})
    );
    // Its turn is gone: a repeated end shows nothing and asks for nothing.
    assert!(feed(&mut mapper, &late[1..]).is_empty());
    assert!(mapper.state_sizes().contains(&("settled", 0)));
}

/// The events among `outs`, as JSON.
fn events(outs: &[Out]) -> Vec<Value> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
            _ => None,
        })
        .collect()
}

/// The `pendingBackgroundTasks` of each `provider_thread.updated` among `outs`.
fn rosters(outs: &[Out]) -> Vec<Value> {
    events(outs)
        .into_iter()
        .filter(|e| e["type"] == "provider_thread.updated")
        .map(|e| e["providerThread"]["pendingBackgroundTasks"].clone())
        .collect()
}

/// `conn_background_wait` on Codex: a running command the agent waits on shows on the provider
/// thread as an awaited command while its turn runs and after it completed. It leaves only
/// after its end asked for the wake, so the engine queues the wake run first.
#[test]
fn an_awaited_command_stays_on_the_roster_until_its_wake_is_requested() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    // By process id (Codex's `session ID`); an id that names nothing does not match.
    let matched =
        mapper.await_background_tasks("th", &["9".into(), "nope".into(), "9".into()], true);
    assert_eq!(matched, ["9"]);
    let mut outs = Vec::new();
    mapper.publish_background(&mut outs);
    let shown = rosters(&outs);
    assert_eq!(shown.len(), 1, "{outs:?}");
    let task = &shown[0][0];
    assert_eq!(shown[0].as_array().unwrap().len(), 1);
    assert_eq!(task["taskId"], "9");
    assert_eq!(task["kind"], "command");
    assert_eq!(task["awaited"], true);
    assert_eq!(task["nativeItemId"], "c1");
    assert_eq!(task["command"], "npm test");
    assert!(mapper.has_awaited_background_work());
    // Publishing again shows nothing new.
    let mut again = Vec::new();
    mapper.publish_background(&mut again);
    assert!(again.is_empty());

    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": "tu", "status": "completed", "completedAt": 3}}}),
        ],
    );
    assert!(
        rosters(&outs).is_empty(),
        "the command still runs: {outs:?}"
    );
    // The item id names it too, after its turn completed.
    assert_eq!(
        mapper.await_background_tasks("th", &["c1".into()], true),
        ["c1"]
    );

    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
            "item": {"type": "commandExecution", "id": "c1", "command": "npm test", "status": "completed",
                "exitCode": 0, "aggregatedOutput": "ok\n"}}}),
        ],
    );
    let kinds: Vec<Value> = events(&outs).iter().map(|e| e["type"].clone()).collect();
    assert_eq!(
        kinds,
        [
            "node.updated",
            "turn_item.updated",
            "continuation.requested",
            "provider_thread.updated"
        ]
    );
    assert_eq!(rosters(&outs), [json!([])]);
    // A command that already ended matches nothing.
    assert!(
        mapper
            .await_background_tasks("th", &["9".into()], true)
            .is_empty()
    );
    assert!(mapper.state_sizes().contains(&("awaited", 0)));
}

/// An unmarked command is a dev server as often as a wait: it never shows on the roster.
/// Unmarking and a stopped turn take an awaited command off it, with no wake.
#[test]
fn only_a_marked_running_command_is_on_the_roster() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": "tu", "status": "completed", "completedAt": 3}}}),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
            "item": {"type": "commandExecution", "id": "c1", "command": "npm test", "status": "completed", "exitCode": 0}}}),
        ],
    );
    assert!(rosters(&outs).is_empty(), "{outs:?}");
    assert_eq!(wakes(&outs).len(), 1);

    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    mapper.await_background_tasks("th", &["9".into()], true);
    let mut outs = Vec::new();
    mapper.publish_background(&mut outs);
    assert_eq!(rosters(&outs).len(), 1);
    assert_eq!(
        mapper.await_background_tasks("th", &["9".into()], false),
        ["9"]
    );
    let mut outs = Vec::new();
    mapper.publish_background(&mut outs);
    assert_eq!(rosters(&outs), [json!([])]);

    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    mapper.await_background_tasks("th", &["9".into()], true);
    let _ = mapper.handle(Inbound::from_value(json!({"method": "turn/started",
        "params": {"threadId": "th", "turn": {"id": "tu", "status": "inProgress"}}})));
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": "tu", "status": "interrupted", "completedAt": 3}}}),
        ],
    );
    assert!(wakes(&outs).is_empty());
    assert_eq!(rosters(&outs), [json!([])]);
    // Another thread's commands are not this one's.
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    assert!(
        mapper
            .await_background_tasks("other", &["9".into()], true)
            .is_empty()
    );
}

/// Completes root turn `tu{n}` on `th` with command `c{n}` (process `p{n}`) left running.
fn settle_turn_with_command(mapper: &mut Mapper<FixedEnv>, n: usize) {
    let ts: Value = turn_fixture("simple");
    mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
    let turn = format!("tu{n}");
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": turn, "startedAt": null}}));
    let _ = feed(
        mapper,
        &[
            json!({"method": "item/started", "params": {"threadId": "th", "turnId": turn,
            "item": {"type": "commandExecution", "id": format!("c{n}"), "command": "npm run dev",
                "processId": format!("p{n}"), "status": "inProgress"}}}),
            json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": turn, "status": "completed", "completedAt": 3}}}),
        ],
    );
}

/// More completed turns with running commands than the mapper keeps: the oldest turns without
/// an awaited command go first, so the awaited command still wakes the agent when it ends.
#[test]
fn an_awaited_command_outlives_the_settled_turn_limit() {
    let mut mapper = Mapper::new(FixedEnv::default());
    settle_turn_with_command(&mut mapper, 0);
    assert_eq!(
        mapper.await_background_tasks("th", &["p0".into()], true),
        ["p0"]
    );
    assert!(mapper.has_awaited_background_work());
    for n in 1..=20 {
        settle_turn_with_command(&mut mapper, n);
    }
    assert!(mapper.state_sizes().contains(&("settled", 16)));
    assert!(mapper.has_awaited_background_work());
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu0",
            "item": {"type": "commandExecution", "id": "c0", "command": "npm test", "status": "completed", "exitCode": 0}}}),
        ],
    );
    assert_eq!(wakes(&outs).len(), 1, "{outs:?}");
    assert_eq!(rosters(&outs), [json!([])]);
    assert!(!mapper.has_awaited_background_work());
    // The oldest unawaited turn went: its command's end shows nothing.
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu1",
            "item": {"type": "commandExecution", "id": "c1", "command": "npm run dev", "status": "completed", "exitCode": 0}}}),
        ],
    );
    assert!(outs.is_empty(), "{outs:?}");
}

/// A stopped turn's commands end with it (`terminalizeRunningCommandItems`); no wake.
#[test]
fn a_stopped_turns_command_asks_for_no_wake() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "turn/completed", "params": {"threadId": "th",
                "turn": {"id": "tu", "status": "interrupted", "completedAt": 3}}}),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
                "item": {"type": "commandExecution", "id": "c1", "command": "npm test", "status": "completed", "exitCode": 0}}}),
        ],
    );
    assert!(wakes(&outs).is_empty());
    assert!(mapper.state_sizes().contains(&("settled", 0)));
}

/// `thread/closed`: a settled turn's running commands end as interrupted, with no wake.
#[test]
fn a_closed_thread_ends_a_settled_turns_commands() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "turn/completed", "params": {"threadId": "th",
                "turn": {"id": "tu", "status": "completed", "completedAt": 3}}}),
            json!({"method": "thread/closed", "params": {"threadId": "th"}}),
        ],
    );
    assert!(wakes(&outs).is_empty());
    let row = outs
        .iter()
        .filter_map(|o| match o {
            Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
            _ => None,
        })
        .find(|e| e["type"] == "turn_item.updated" && e["turnItem"]["type"] == "command_execution")
        .expect("the command row ends");
    assert_eq!(row["turnItem"]["status"], "interrupted");
    assert!(mapper.state_sizes().contains(&("settled", 0)));
}

/// A subagent that ends while its root turn still runs asks for no wake: the root turn gets
/// the result itself. Nor does one whose root turn was stopped.
#[test]
fn a_subagent_wakes_its_parent_only_after_a_completed_root_turn() {
    for (root_end_first, root_status, wake) in [
        (false, "completed", false),
        (true, "interrupted", false),
        (true, "completed", true),
    ] {
        let mut mapper = Mapper::new(FixedEnv::default());
        let ts: Value = turn_fixture("simple");
        mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
        let _ = feed(
            &mut mapper,
            &[
                json!({"method": "item/started", "params": {"threadId": "th", "turnId": "tu",
                    "item": {"type": "subAgentActivity", "id": "a1", "kind": "started",
                        "agentThreadId": "child", "agentPath": "/root/helper"}}}),
                json!({"method": "turn/started", "params": {"threadId": "child",
                    "turn": {"id": "ct", "status": "inProgress", "startedAt": 1}}}),
            ],
        );
        let root_end = json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": "tu", "status": root_status, "completedAt": 3}}});
        let child_end = json!({"method": "turn/completed", "params": {"threadId": "child",
            "turn": {"id": "ct", "status": "completed", "completedAt": 4}}});
        let frames = if root_end_first {
            vec![root_end, child_end]
        } else {
            vec![child_end, root_end]
        };
        let found = wakes(&feed(&mut mapper, &frames));
        assert_eq!(
            found.len(),
            usize::from(wake),
            "{root_end_first} {root_status}: {found:?}"
        );
        if wake {
            assert_eq!(found[0]["detail"], "Subagent completed: /root/helper");
            assert_eq!(
                found[0]["notification"]["summary"],
                "Subagent \"/root/helper\" finished"
            );
            assert_eq!(found[0]["delivery"], "message_text");
        }
    }
}

/// A close on an app-server that keeps serving other sessions ends the root turn but not a
/// subagent's: the child may still run there, and the root's terminal waits for it. A close
/// that stops the process ends both, and its terminal names the close as its cause.
#[test]
fn a_shared_close_leaves_a_running_subagent_open() {
    for shared in [true, false] {
        let mut mapper = Mapper::new(FixedEnv::default());
        let ts: Value = turn_fixture("simple");
        mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
        let _ = feed(
            &mut mapper,
            &[
                json!({"method": "item/started", "params": {"threadId": "th", "turnId": "tu",
                    "item": {"type": "subAgentActivity", "id": "a1", "kind": "started",
                        "agentThreadId": "child", "agentPath": "/root/helper"}}}),
                json!({"method": "turn/started", "params": {"threadId": "child",
                    "turn": {"id": "ct", "status": "inProgress", "startedAt": 1}}}),
            ],
        );
        mapper.begin_close();
        let events: Vec<Value> = mapper
            .on_close(shared)
            .into_iter()
            .filter_map(|o| match o {
                Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
                _ => None,
            })
            .collect();
        let ended = |kind: &str| {
            events.iter().any(|e| {
                e["type"] == kind
                    && [&e["node"], &e["task"], &e["subagent"]]
                        .iter()
                        .any(|row| row["kind"] == "subagent" || row["origin"] == "provider_native")
                    && [
                        &e["node"]["status"],
                        &e["task"]["status"],
                        &e["subagent"]["status"],
                    ]
                    .iter()
                    .any(|s| *s == "interrupted")
            })
        };
        let child_turn_ended = events.iter().any(|e| {
            e["type"] == "provider_turn.updated"
                && e["providerTurn"]["nativeTurnRef"]["nativeId"] == "ct"
        });
        let root_ended = events.iter().any(|e| {
            e["type"] == "provider_turn.updated"
                && e["providerTurn"]["nativeTurnRef"]["nativeId"] == "tu"
                && e["providerTurn"]["status"] == "interrupted"
        });
        assert!(root_ended, "shared={shared}: {events:?}");
        // An interrupted root's terminal waits for its running child (`emitOrDeferRootTerminal`).
        // The close says it ended the turn, so the engine never takes it for a Stop.
        let terminal = events.iter().any(|e| {
            e["type"] == "turn.terminal"
                && e["status"] == "interrupted"
                && e["cause"] == "sessionClosed"
        });
        assert_eq!(terminal, !shared, "shared={shared}: {events:?}");
        assert_eq!(
            ended("node.updated") || child_turn_ended,
            !shared,
            "shared={shared}: {events:?}"
        );
    }
}

/// Deferred root terminals wait per native root turn (`deferredRootTerminals`): a second
/// interrupted root releases neither, and each goes out once its own descendants end.
#[test]
fn each_deferred_root_terminal_waits_for_its_own_descendants() {
    let mut mapper = Mapper::new(FixedEnv::default());
    let ts: Value = turn_fixture("simple");
    let terminals = |out: Vec<Out>| -> Vec<String> {
        out.into_iter()
            .filter_map(|o| match o {
                Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
                _ => None,
            })
            .filter(|e| e["type"] == "turn.terminal")
            .map(|e| e["providerTurnId"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    for (turn, child, child_turn) in [("tu", "c1", "ct1"), ("tu2", "c2", "ct2")] {
        mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": turn, "startedAt": null}}));
        let out = feed(
            &mut mapper,
            &[
                json!({"method": "item/started", "params": {"threadId": "th", "turnId": turn,
                    "item": {"type": "subAgentActivity", "id": child, "kind": "started",
                        "agentThreadId": child, "agentPath": "/root/helper"}}}),
                json!({"method": "turn/started", "params": {"threadId": child,
                    "turn": {"id": child_turn, "status": "inProgress", "startedAt": 1}}}),
                json!({"method": "turn/completed", "params": {"threadId": "th",
                    "turn": {"id": turn, "status": "interrupted", "completedAt": 3}}}),
            ],
        );
        assert_eq!(terminals(out), Vec::<String>::new(), "{turn}");
    }
    let child_ends = |child: &str, child_turn: &str| {
        json!({"method": "turn/completed", "params": {"threadId": child,
            "turn": {"id": child_turn, "status": "completed", "completedAt": 4}}})
    };
    let second = terminals(feed(&mut mapper, &[child_ends("c2", "ct2")]));
    assert_eq!(second.len(), 1, "{second:?}");
    assert!(second[0].ends_with(":tu2"), "{second:?}");
    let first = terminals(feed(&mut mapper, &[child_ends("c1", "ct1")]));
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].ends_with(":tu"), "{first:?}");
}

/// `interruptTurn` stops what settled turns in a Stop's lineage left running, a subagent's
/// included (`settledTurnContexts.filter(inLineage)`).
#[test]
fn a_stops_lineage_reaches_a_settled_subagents_terminal() {
    let mut mapper = Mapper::new(FixedEnv::default());
    let ts: Value = turn_fixture("simple");
    mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let _ = feed(
        &mut mapper,
        &[
            json!({"method": "item/started", "params": {"threadId": "th", "turnId": "tu",
                "item": {"type": "subAgentActivity", "id": "a1", "kind": "started",
                    "agentThreadId": "child", "agentPath": "/root/helper"}}}),
            json!({"method": "turn/started", "params": {"threadId": "child",
                "turn": {"id": "ct", "status": "inProgress", "startedAt": 1}}}),
            json!({"method": "item/started", "params": {"threadId": "child", "turnId": "ct",
                "item": {"type": "commandExecution", "id": "c7", "command": "npm run dev",
                    "processId": "7", "status": "inProgress"}}}),
            json!({"method": "turn/completed", "params": {"threadId": "child",
                "turn": {"id": "ct", "status": "completed", "completedAt": 4}}}),
        ],
    );
    let roots = mapper.lineage_roots("tu");
    assert_eq!(
        mapper.settled_processes(&roots),
        [("child".to_owned(), "7".to_owned())]
    );
}

#[test]
fn resumed_child_thread_keeps_updating_on_interacted_after_restart() {
    let mut mapper = Mapper::new(FixedEnv::default());
    let ts: Value = turn_fixture("simple");
    mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let registered = feed(
        &mut mapper,
        &[
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
            "item": {"type": "subAgentActivity", "id": "a2", "kind": "interacted",
                "agentThreadId": "child-1", "agentPath": "/root/helper"}}}),
        ],
    );
    let created: Vec<_> = registered
        .iter()
        .filter_map(|o| match o {
            Out::Event(conn_provider::ProviderEvent::AppThreadCreated {
                app_thread,
                create_only,
            }) => Some((app_thread, *create_only)),
            _ => None,
        })
        .collect();
    assert_eq!(created.len(), 1, "expected one resumed app_thread.created");
    assert_eq!(created[0].1, Some(true), "resumed child must be createOnly");
    let child_thread_id = conn_contract::to_json(created[0].0)["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let placeholder_root = registered.iter().any(|o| match o {
        Out::Event(conn_provider::ProviderEvent::NodeUpdated { node }) => {
            let n = conn_contract::to_json(node);
            n["threadId"] == child_thread_id && n["kind"] == "root_turn"
        }
        _ => false,
    });
    assert!(
        !placeholder_root,
        "resumed child must not emit a placeholder root_turn node"
    );

    let child_turn = feed(
        &mut mapper,
        &[
            json!({"method": "turn/started", "params": {"threadId": "child-1",
                "turn": {"id": "ct-2", "status": "inProgress", "startedAt": 10}}}),
            json!({"method": "item/completed", "params": {"threadId": "child-1", "turnId": "ct-2",
                "item": {"type": "agentMessage", "id": "m2", "text": "SECOND_DONE"}}}),
            json!({"method": "turn/completed", "params": {"threadId": "child-1",
                "turn": {"id": "ct-2", "status": "completed", "completedAt": 12}}}),
        ],
    );
    let has_reply = child_turn.iter().any(|o| match o {
        Out::Event(conn_provider::ProviderEvent::MessageUpdated { message }) => {
            let m = conn_contract::to_json(message);
            m["threadId"] == child_thread_id && m["text"] == "SECOND_DONE"
        }
        _ => false,
    });
    assert!(
        has_reply,
        "resumed child must emit its post-restart assistant reply"
    );
}

#[test]
fn interacted_targeting_root_thread_is_not_registered_as_child() {
    let mut mapper = Mapper::new(FixedEnv::default());
    let ts: Value = turn_fixture("simple");
    mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
            "item": {"type": "subAgentActivity", "id": "a-root", "kind": "interacted",
                "agentThreadId": "th", "agentPath": "/root"}}}),
        ],
    );
    assert!(
        !outs.iter().any(|o| matches!(
            o,
            Out::Event(conn_provider::ProviderEvent::AppThreadCreated { .. })
        )),
        "messaging the root thread must never register it as a child"
    );
}

#[test]
fn deferred_mcp_app_uses_t3s_failed_cli_result() {
    let recording: Value = serde_json::from_str(include_str!("../testdata/mcp-app.json")).unwrap();
    let saved: Value = serde_json::from_str(include_str!("../testdata/ts/simple.json")).unwrap();
    let input = turn_input(&saved["startTurn"][0]);
    let entries = recording["transcript"]["entries"].as_array().unwrap();
    let native = entries
        .iter()
        .find(|entry| entry["frame"]["method"] == "turn/start")
        .unwrap()["frame"]["params"]["threadId"]
        .as_str()
        .unwrap();
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn(native, &input);
    let mut captures = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry["type"] == "emit_inbound" && entry["frame"]["method"].is_string())
    {
        for output in mapper.handle(Inbound::from_value(entry["frame"].clone())) {
            if let Out::Event(conn_provider::ProviderEvent::McpAppCapture { turn_item, source }) =
                output
            {
                captures.push((turn_item, source));
            }
        }
    }
    assert_eq!(
        captures.len(),
        1,
        "the recorded failed result still requests App capture"
    );
    let (item, source) = &captures[0];
    let item = conn_contract::to_json(item);
    assert_eq!(item["status"], "failed");
    assert_eq!(source.resource_uri, "ui://weather/dashboard");
    assert_eq!(
        item["output"]["structuredContent"],
        recording["result"]["structuredContent"]
    );
}

/// A Codex goal on `th`.
fn codex_goal(status: &str) -> Value {
    json!({"threadId": "th", "objective": "Ship", "status": status, "tokenBudget": null,
        "tokensUsed": 1, "timeUsedSeconds": 1, "createdAt": 1, "updatedAt": 2})
}

/// The goal turn `g1` on `th`, started by a `/goal` whose updates are held while the goal
/// activates (`runGoalCommand`, `activateGoal`), with its goal answered active.
fn activating_goal_turn(mapper: &mut Mapper<FixedEnv>) {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let _ =
        mapper.remember_root_thread("th", conn_contract::to_json(&input.provider_thread), false);
    mapper.hold_goal_updates("th");
    mapper.begin_goal_activation("th");
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "g1", "startedAt": null}}));
    let version = mapper.goal_version();
    assert!(mapper.store_goal_answer("th", &codex_goal("active"), version));
}

fn event_types(outs: &[Out]) -> Vec<String> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Event(e) => Some(serde_json::to_value(e).unwrap()["type"].clone()),
            _ => None,
        })
        .filter_map(|t| t.as_str().map(str::to_owned))
        .collect()
}

/// `emitGoalUpdate` before `settleGoalHold`: a goal that completes while its updates are held
/// (the `/goal` is still activating) settles the held run only after its row shows.
#[test]
fn a_held_goal_row_shows_before_the_run_settles() {
    let mut mapper = Mapper::new(FixedEnv::default());
    activating_goal_turn(&mut mapper);
    let mut outs = feed(
        &mut mapper,
        &[
            json!({"method": "turn/completed", "params": {"threadId": "th",
                "turn": {"id": "g1", "status": "completed", "completedAt": 3}}}),
            json!({"method": "thread/goal/updated", "params": {"threadId": "th",
                "turnId": "g1", "goal": codex_goal("complete")}}),
        ],
    );
    outs.extend(mapper.release_goal_updates("th"));
    outs.extend(mapper.end_goal_activation("th"));
    let types = event_types(&outs);
    let row = types.iter().position(|t| t == "provider_thread.updated");
    let terminal = types.iter().position(|t| t == "turn.terminal");
    assert!(
        row.is_some() && terminal.is_some() && row < terminal,
        "{types:?}"
    );
}

/// `goalsByNativeThread` is per native thread: a goal notification on another thread (a
/// subagent's) does not make an answer for this thread stale.
#[test]
fn a_goal_answer_is_stale_only_after_its_own_threads_notification() {
    let mut mapper = Mapper::new(FixedEnv::default());
    let version = mapper.goal_version();
    let _ = feed(
        &mut mapper,
        &[
            json!({"method": "thread/goal/updated", "params": {"threadId": "child",
                "turnId": null, "goal": codex_goal("active")}}),
        ],
    );
    assert!(mapper.store_goal_answer("th", &codex_goal("active"), version));
    assert_eq!(mapper.goal_status("th").as_deref(), Some("active"));
    let version = mapper.goal_version();
    let _ = feed(
        &mut mapper,
        &[
            json!({"method": "thread/goal/updated", "params": {"threadId": "th",
                "turnId": null, "goal": codex_goal("complete")}}),
        ],
    );
    assert!(!mapper.store_goal_answer("th", &codex_goal("paused"), version));
    assert_eq!(mapper.goal_status("th").as_deref(), Some("complete"));
}

/// Upstream's `hook/completed` cases: a stopped hook's reason rides the matching turn's completed
/// or interrupted terminal, never a failed one. A hook that completed, a stop naming another
/// turn or thread, a stop text that JavaScript's `trim` empties, and the next ordinary turn
/// carry none.
#[test]
fn a_hook_that_stops_a_turn_gives_its_terminal_the_reason() {
    let hook_with = |turn: &str, thread: &str, status: &str, stop: &str| {
        json!({"method": "hook/completed", "params": {"threadId": thread, "turnId": turn, "run": {
        "id": "checkpoint-hook", "eventName": "preCompact", "source": "project",
        "sourcePath": "/fixture/.codex/hooks.json", "scope": "turn", "executionMode": "sync",
        "handlerType": "command", "displayOrder": 1, "startedAt": 1_782_622_440,
        "status": status, "entries": [
            {"kind": "feedback", "text": "ignored"},
            {"kind": "stop", "text": stop},
        ]}}})
    };
    let hook = |turn: &str, thread: &str, status: &str| {
        hook_with(
            turn,
            thread,
            status,
            " Save a current task checkpoint before compaction. ",
        )
    };
    let ended = |turn: &str, status: &str| {
        json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": turn, "status": status, "completedAt": 3}}})
    };
    let terminal = |outs: &[Out]| {
        outs.iter()
            .filter_map(|o| match o {
                Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
                _ => None,
            })
            .find(|e| e["type"] == "turn.terminal")
            .expect("a terminal")
    };
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let run = |mapper: &mut Mapper<FixedEnv>, turn: &str, status: &str, frames: &[Value]| {
        mapper.begin_turn("th", &input);
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": turn, "startedAt": null}}));
        let mut frames = frames.to_vec();
        frames.push(ended(turn, status));
        terminal(&feed(mapper, &frames))
    };
    let reason = "preCompact hook (project): Save a current task checkpoint before compaction.";

    let mut mapper = Mapper::new(FixedEnv::default());
    let stopped = run(
        &mut mapper,
        "tu1",
        "completed",
        &[hook("tu1", "th", "stopped")],
    );
    assert_eq!(stopped["status"], "completed");
    assert_eq!(stopped["reason"], reason);
    let next = run(&mut mapper, "tu-next", "completed", &[]);
    assert!(next.get("reason").is_none(), "the next turn: {next}");
    let interrupted = run(
        &mut mapper,
        "tu-int",
        "interrupted",
        &[hook("tu-int", "th", "stopped")],
    );
    assert_eq!(interrupted["status"], "interrupted");
    assert_eq!(interrupted["reason"], reason);
    let failed = run(
        &mut mapper,
        "tu-fail",
        "failed",
        &[hook("tu-fail", "th", "stopped")],
    );
    assert_eq!(failed["status"], "failed");
    assert!(failed.get("reason").is_none(), "a failed turn: {failed}");
    for frames in [
        vec![hook("tu2", "th", "completed")],
        vec![hook("other-turn", "th", "stopped")],
        vec![hook("tu2", "other-thread", "stopped")],
        vec![hook_with("tu2", "th", "stopped", "\u{feff}")],
    ] {
        // A fresh mapper per case: an ended turn id is remembered and never reused.
        mapper = Mapper::new(FixedEnv::default());
        let ended = run(&mut mapper, "tu2", "completed", &frames);
        assert!(ended.get("reason").is_none(), "{frames:?}: {ended}");
    }
}

/// Upstream's hook warning case (#51195): a completed hook's warning entries show as a
/// `system_notice` item on the turn it names, titled with the hook. The frame is verbatim
/// from codex-cli 0.174.0 for a hook printing `{"systemMessage": ...}`. A hook that fires
/// twice gets a second item; a warning naming another thread shows nothing; a stopped hook
/// with a warning shows both the notice and the stop reason.
#[test]
fn a_hook_warning_shows_as_a_system_notice() {
    let hook = |thread: &str, status: &str, entries: Value| {
        json!({"method": "hook/completed", "params": {"threadId": thread, "turnId": "tu1",
        "run": {
            "id": "user-prompt-submit:0:/workspace/.codex/hooks.json",
            "eventName": "userPromptSubmit", "handlerType": "command",
            "executionMode": "sync", "scope": "turn",
            "sourcePath": "/workspace/.codex/hooks.json", "source": "project",
            "displayOrder": 0, "status": status, "statusMessage": null,
            "startedAt": 1_782_622_440, "completedAt": 1_782_622_440, "durationMs": 16,
            "entries": entries,
        }}})
    };
    let warning = json!([{"kind": "warning", "text": " Test hook warning "}]);
    let ended = json!({"method": "turn/completed", "params": {"threadId": "th",
        "turn": {"id": "tu1", "status": "completed", "completedAt": 3}}});
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let run = |frames: &[Value]| {
        let mut mapper = Mapper::new(FixedEnv::default());
        mapper.begin_turn("th", &input);
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu1", "startedAt": null}}));
        let mut frames = frames.to_vec();
        frames.push(ended.clone());
        json_events(&feed(&mut mapper, &frames))
    };
    let notices = |events: &[Value]| -> Vec<Value> {
        events
            .iter()
            .filter(|e| {
                e["type"] == "turn_item.updated" && e["turnItem"]["type"] == "system_notice"
            })
            .map(|e| e["turnItem"].clone())
            .collect()
    };
    let terminal = |events: &[Value]| {
        events
            .iter()
            .find(|e| e["type"] == "turn.terminal")
            .cloned()
            .expect("a terminal")
    };

    let events = run(&[hook("th", "completed", warning.clone())]);
    let shown = notices(&events);
    assert_eq!(shown.len(), 1, "{events:?}");
    let notice = &shown[0];
    assert_eq!(notice["title"], "userPromptSubmit hook (project)");
    assert_eq!(notice["message"], "Test hook warning");
    assert_eq!(notice["status"], "completed");
    assert_eq!(notice["nativeItemRef"]["strength"], "weak");
    assert_eq!(notice["completedAt"], notice["startedAt"]);
    let _: conn_contract::OrchestrationV2TurnItem = from_json(notice.clone()).unwrap();
    let terminal_event = terminal(&events);
    assert_eq!(terminal_event["status"], "completed");
    assert!(terminal_event.get("reason").is_none(), "{terminal_event}");

    let twice = notices(&run(&[
        hook("th", "completed", warning.clone()),
        hook("th", "completed", warning.clone()),
    ]));
    assert_eq!(twice.len(), 2);
    assert_ne!(twice[0]["id"], twice[1]["id"]);
    assert!(twice[0]["ordinal"].as_u64() < twice[1]["ordinal"].as_u64());

    assert!(notices(&run(&[hook("other-thread", "completed", warning)])).is_empty());
    assert!(
        notices(&run(&[hook(
            "th",
            "completed",
            json!([{"kind": "warning", "text": "\u{feff}"}, {"kind": "feedback", "text": "x"}])
        )]))
        .is_empty()
    );

    let both = run(&[hook(
        "th",
        "stopped",
        json!([{"kind": "warning", "text": "Careful"}, {"kind": "stop", "text": "Halt"}]),
    )]);
    assert_eq!(notices(&both).len(), 1);
    assert_eq!(
        terminal(&both)["reason"],
        "userPromptSubmit hook (project): Halt"
    );
}

/// Drives the mapper through a Conn recording (`testdata/cli/<name>.ndjson`): each outbound
/// `turn/start` begins a turn with `input`, its response registers it, every inbound frame
/// goes to the mapper. The events, and what was skipped.
fn replay_recording(name: &str, input: &TurnInput) -> (Vec<Value>, Vec<String>) {
    let transcript = read(format!("testdata/cli/{name}.ndjson"));
    let mut mapper = Mapper::new(FixedEnv::default());
    let mut turn_starts: Vec<(u64, String)> = Vec::new();
    let mut outs = Vec::new();
    for line in transcript.lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        let frame = &entry["frame"];
        match entry["type"].as_str().unwrap() {
            "expect_outbound" if frame["method"] == "turn/start" => {
                let thread = frame["params"]["threadId"].as_str().unwrap().to_owned();
                mapper.begin_turn(&thread, input);
                turn_starts.push((frame["id"].as_u64().unwrap(), thread));
            }
            "emit_inbound" => match Inbound::from_value(frame.clone()) {
                Inbound::Response {
                    id,
                    result: Ok(result),
                } => {
                    if let Some(i) = turn_starts.iter().position(|(rid, _)| *rid == id) {
                        let (_, thread) = turn_starts.remove(i);
                        outs.extend(mapper.turn_start_result(&thread, &result));
                    }
                }
                Inbound::Response { .. } => {}
                inbound => outs.extend(mapper.handle(inbound)),
            },
            _ => {}
        }
    }
    let skipped = outs
        .iter()
        .filter_map(|o| match o {
            Out::Skipped(kind) => Some(kind.clone()),
            _ => None,
        })
        .collect();
    (json_events(&outs), skipped)
}

/// The latest state of each turn item of `kind`, in first-seen order.
fn last_items(events: &[Value], kind: &str) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    for event in events {
        let item = &event["turnItem"];
        if event["type"] != "turn_item.updated" || item["type"] != kind {
            continue;
        }
        match items.iter_mut().find(|i| i["id"] == item["id"]) {
            Some(seen) => *seen = item.clone(),
            None => items.push(item.clone()),
        }
    }
    items
}

/// Codex 0.174.0, recorded live against gpt-6-luna at high effort through Conn's own session
/// (`live_codex_reasoning_summaries`): a reasoning item, a commentary, a command, a second
/// reasoning item, the answer. 0.174 sends each summary part whole after its
/// `summaryPartAdded` (`concurrent_reasoning_summaries`, which upstream and Conn already set per
/// thread). Every frame maps; each summary is its own completed reasoning item.
#[test]
fn a_codex_0174_turn_maps_each_reasoning_summary_to_its_own_item() {
    let ts: Value = turn_fixture("simple");
    let (events, skipped) =
        replay_recording("live_0174_reasoning", &turn_input(&ts["startTurn"][0]));
    assert!(skipped.is_empty(), "skipped: {skipped:?}");
    for event in &events {
        let _: conn_provider::ProviderEvent =
            from_json(event.clone()).unwrap_or_else(|e| panic!("{e}: {event}"));
    }
    let reasoning = last_items(&events, "reasoning");
    let texts: Vec<&str> = reasoning
        .iter()
        .map(|i| i["text"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        texts,
        [
            "**Preparing to read numbers.txt**",
            "**Computing pair sums**"
        ],
        "{reasoning:?}"
    );
    assert!(
        reasoning.iter().all(|i| i["status"] == "completed"),
        "{reasoning:?}"
    );
    let commands = last_items(&events, "command_execution");
    assert_eq!(commands.len(), 1, "{events:?}");
    assert_eq!(commands[0]["status"], "completed");
    let answer: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "message.updated")
        .map(|e| &e["message"])
        .collect();
    assert_eq!(answer.last().unwrap()["text"], "23 and 8");
    let terminal = events
        .iter()
        .find(|e| e["type"] == "turn.terminal")
        .unwrap();
    assert_eq!(terminal["status"], "completed", "{terminal}");
}

/// Codex's own sequential-cutoff case (`sequential_cutoff_renders_done_summaries_for_active_
/// reasoning_item`, 0.174.0) in the recorded frame shape: two summary parts of one item, each
/// whole, with a second item's part between them. Three summaries, three items.
#[test]
fn concurrent_summary_parts_each_become_their_own_reasoning_item() {
    let ts: Value = turn_fixture("simple");
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
    let ids = |item: &str| json!({"threadId": "th", "turnId": "tu", "itemId": item});
    let part = |item: &str, index: u64| {
        let mut params = ids(item);
        params["summaryIndex"] = json!(index);
        json!({"method": "item/reasoning/summaryPartAdded", "params": params})
    };
    let text = |item: &str, index: u64, delta: &str| {
        let mut params = ids(item);
        params["summaryIndex"] = json!(index);
        params["delta"] = json!(delta);
        json!({"method": "item/reasoning/summaryTextDelta", "params": params})
    };
    let item = |method: &str, id: &str, summary: Value| {
        json!({"method": method, "params": {"threadId": "th", "turnId": "tu", "item": {
            "type": "reasoning", "id": id, "summary": summary, "content": []}}})
    };
    let events = json_events(&feed(
        &mut mapper,
        &[
            item("item/started", "rs_a", json!([])),
            part("rs_a", 0),
            text("rs_a", 0, "step one"),
            item("item/started", "rs_b", json!([])),
            part("rs_b", 0),
            text("rs_b", 0, "other item"),
            part("rs_a", 1),
            text("rs_a", 1, "step two"),
            item("item/completed", "rs_a", json!(["step one", "step two"])),
            item("item/completed", "rs_b", json!(["other item"])),
        ],
    ));
    // Ordinals follow the order the parts arrived in; a part is emitted when its item ends.
    let mut reasoning = last_items(&events, "reasoning");
    reasoning.sort_by_key(|i| i["ordinal"].as_u64());
    let texts: Vec<&str> = reasoning
        .iter()
        .map(|i| i["text"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        texts,
        ["step one", "other item", "step two"],
        "{reasoning:?}"
    );
    assert!(
        reasoning.iter().all(|i| i["status"] == "completed"),
        "{reasoning:?}"
    );
    let ids: std::collections::HashSet<&str> =
        reasoning.iter().filter_map(|i| i["id"].as_str()).collect();
    assert_eq!(ids.len(), 3);
}

fn json_events(outs: &[Out]) -> Vec<Value> {
    outs.iter()
        .filter_map(|o| match o {
            Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
            _ => None,
        })
        .collect()
}

#[test]
fn file_changes_include_each_hunk_and_the_move_destination() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let outs = feed(
        &mut mapper,
        &[
            json!({"method":"item/completed","params":{"threadId":"th","turnId":"tu","item":{
        "type":"fileChange","id":"files","status":"completed","changes":[
            {"path":"original","kind":{"type":"update","move_path":"renamed"},"diff":"@@ -1 +1 @@\n-before\n+after"},
            {"path":"new file","kind":{"type":"add"},"diff":"one\ntwo"},
            {"path":"removed","kind":{"type":"delete"},"diff":"gone\n"}]}}}),
        ],
    );
    let items = json_events(&outs);
    let patch = items
        .iter()
        .find_map(|e| e["turnItem"]["diffStr"].as_str())
        .unwrap();
    assert_eq!(patch.matches("diff --git ").count(), 3);
    assert!(patch.contains("b/renamed"));
    assert!(patch.contains("+one\n+two\n\\ No newline at end of file"));
    assert!(patch.contains("+++ /dev/null\n@@ -1,1 +0,0 @@\n-gone"));
}

#[test]
fn async_questions_stay_message_answerable_after_the_native_turn_ends() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let outs = feed(
        &mut mapper,
        &[
            json!({"method":"item/completed","params":{"threadId":"th","turnId":"tu","item":{"type":"agentMessage","id":"async","text":"prompt","delivery":"async","questions":[{"title":"Proceed?","options":["Yes","No"]}]}}}),
            json!({"method":"turn/completed","params":{"threadId":"th","turn":{"id":"tu","status":"completed"}}}),
        ],
    );
    let events = json_events(&outs);
    let req = events.iter().find_map(|e| e.get("runtimeRequest")).unwrap();
    assert_eq!(req["responseCapability"], json!({"type":"message"}));
    assert_eq!(req["nativeRequestRef"]["nativeId"], "async:async");
    let item = events
        .iter()
        .find(|e| e["turnItem"]["type"] == "user_input_request")
        .unwrap();
    assert_eq!(item["turnItem"]["responseMode"], "message");
    assert_eq!(
        item["turnItem"]["questions"][0]["options"][1]["label"],
        "No"
    );
}

/// A shell missing from the terminal list after its turn ends as cancelled and holds nothing,
/// even when the agent waits on it: it leaves the roster at once, so no Stop target, mark or
/// roster entry is left for an end Codex may never report. A late end still wakes the agent.
#[test]
fn terminal_inventory_settles_missing_shells_and_keeps_late_results() {
    for awaited in [false, true] {
        let mut mapper = Mapper::new(FixedEnv::default());
        turn_with_command(&mut mapper);
        if awaited {
            assert_eq!(
                mapper.await_background_tasks("th", &["9".into()], true),
                ["9"]
            );
        }
        let shown = feed(
            &mut mapper,
            &[
                json!({"method":"turn/completed","params":{"threadId":"th","turn":{"id":"tu","status":"completed"}}}),
            ],
        );
        assert_eq!(rosters(&shown).len(), usize::from(awaited), "{shown:?}");
        assert!(
            mapper
                .reconcile_terminals("tu", &["9".to_owned()].into_iter().collect())
                .is_empty()
        );
        assert_eq!(mapper.has_awaited_background_work(), awaited);
        let cancelled = mapper.reconcile_terminals("tu", &Default::default());
        assert!(
            json_events(&cancelled)
                .iter()
                .any(|e| e["turnItem"]["status"] == "cancelled")
        );
        let cleared: &[Value] = if awaited { &[json!([])] } else { &[] };
        assert_eq!(rosters(&cancelled), cleared, "{awaited}");
        assert!(!mapper.has_awaited_background_work(), "{awaited}");
        assert!(mapper.idle_targets("th").is_empty(), "{awaited}");
        assert!(mapper.state_sizes().contains(&("awaited", 0)));
        let late = feed(
            &mut mapper,
            &[
                json!({"method":"item/completed","params":{"threadId":"th","turnId":"tu","item":{
            "type":"commandExecution","id":"c1","command":"npm test","processId":"9","status":"completed","exitCode":0}}}),
            ],
        );
        assert_eq!(wakes(&late).len(), 1);
        assert!(rosters(&late).is_empty());
        assert!(
            json_events(&late)
                .iter()
                .any(|e| e["turnItem"]["status"] == "completed")
        );
    }
}

#[test]
fn retry_notices_share_a_deadline_while_output_clears_it() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let notice = json!({"method":"error","params":{"threadId":"th","turnId":"tu","willRetry":true,
        "error":{"message":"Retrying","codexErrorInfo":{"responseStreamDisconnected":{"httpStatusCode":429}}}}});
    let first =
        json_events(&feed(&mut mapper, std::slice::from_ref(&notice)))[0]["turnItem"].clone();
    assert_eq!(first["title"], "Provider retry");
    assert_eq!(first["retry"]["attempt"], 1);
    assert_eq!(first["failure"]["class"], "usage_limit");
    let initial = mapper.retry_deadline().unwrap();
    let mut reported = notice.clone();
    reported["params"]["error"]["message"] = json!("Reconnecting... 2 / 5");
    let updated = json_events(&feed(&mut mapper, &[reported]))[0]["turnItem"].clone();
    assert_eq!(updated["id"], first["id"]);
    assert_eq!(
        updated["retry"],
        json!({"attempt":2,"maxAttempts":5,"retryDelayMs":null})
    );
    assert_eq!(mapper.retry_deadline(), Some(initial));
    let recovery = feed(
        &mut mapper,
        &[
            json!({"method":"item/agentMessage/delta","params":{"threadId":"th","turnId":"tu","itemId":"answer","delta":"progress"}}),
        ],
    );
    let recovered = json_events(&recovery)[0]["turnItem"].clone();
    assert_eq!(recovered["title"], "Provider recovered");
    assert_eq!(recovered["id"], first["id"]);
    assert!(mapper.retry_deadline().is_none());
    feed(&mut mapper, &[notice]);
    let outs = mapper.expire_retries(mapper.retry_deadline().unwrap());
    let events = json_events(&outs);
    let failed = events
        .iter()
        .find(|v| v["turnItem"]["title"] == "Usage limit reached")
        .unwrap();
    assert_ne!(failed["turnItem"]["id"], first["id"]);
    assert_eq!(failed["turnItem"]["failure"]["retryable"], false);
    let end = events
        .iter()
        .find(|e| e["type"] == "turn.terminal")
        .unwrap();
    assert_eq!(end["failure"]["class"], "usage_limit");
    assert_eq!(end["failure"]["retryable"], false);
    assert!(
        outs.iter().any(
            |o| matches!(o,Out::InterruptAbandoned {thread,turn} if thread=="th" && turn=="tu")
        )
    );
}

#[test]
fn early_stop_marks_an_unacknowledged_prompt() {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let mut m = Mapper::new(FixedEnv::default());
    m.begin_turn("th", &input);
    m.mark_prompt_sent("th");
    let _ = m.turn_start_result("th", &json!({"turn":{"id":"tu","startedAt":null}}));
    m.mark_interrupting("tu");
    let outs=m.handle(Inbound::from_value(json!({"method":"turn/completed","params":{"threadId":"th","turn":{"id":"tu","items":[],"status":"interrupted","completedAt":3}}})));
    let row = outs
        .into_iter()
        .find_map(|out| match out {
            Out::Event(conn_provider::ProviderEvent::ProviderTurnUpdated {
                provider_turn, ..
            }) => Some(provider_turn),
            _ => None,
        })
        .expect("ended provider turn");
    assert_eq!(row.prompt_dropped, Some(true));
}

#[test]
fn full_access_auto_accepts_dangerous_commands_unless_managed_network_or_overridden() {
    let ts: Value = turn_fixture("simple");

    let run_case = |policy_patch: Value, extra_params: Value| -> Vec<Out> {
        let mut start = ts["startTurn"][0].clone();
        for (k, v) in policy_patch.as_object().unwrap() {
            start["runtimePolicy"][k] = v.clone();
        }
        let input = turn_input(&start);
        let mut mapper = Mapper::new(FixedEnv::default());
        mapper.begin_turn("th", &input);
        let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu", "startedAt": null}}));
        let mut params = json!({
            "threadId": "th",
            "turnId": "tu",
            "itemId": "exec-rm",
            "command": "/bin/bash -lc 'rm -rf ./node_modules'",
            "startedAtMs": 0,
        });
        for (k, v) in extra_params.as_object().unwrap() {
            params[k] = v.clone();
        }
        mapper.handle(Inbound::from_value(json!({
            "method": "item/commandExecution/requestApproval",
            "id": 0,
            "params": params,
        })))
    };

    // 1. Default full-access dangerous command: auto-accepted without prompting.
    let outs = run_case(json!({"runtimeMode": "full-access"}), json!({}));
    assert!(
        json_events(&outs)
            .iter()
            .all(|e| e["type"] != "runtime_request.updated"),
        "full-access dangerous command should not ask"
    );
    let reply: Value = outs
        .iter()
        .find_map(|o| match o {
            Out::Write(line) => serde_json::from_str(line).ok(),
            _ => None,
        })
        .expect("expected auto-accept reply");
    assert_eq!(reply, json!({"id": 0, "result": {"decision": "accept"}}));

    // 2. Managed-network ask in full-access: still prompts.
    let outs = run_case(
        json!({"runtimeMode": "full-access"}),
        json!({"networkApprovalContext": {"host": "example.com", "protocol": "https"}}),
    );
    assert!(
        json_events(&outs)
            .iter()
            .any(|e| e["type"] == "runtime_request.updated"
                && e["runtimeRequest"]["kind"] == "command"
                && e["runtimeRequest"]["status"] == "pending"),
        "managed-network ask must still prompt"
    );
    assert!(outs.iter().all(|o| !matches!(o, Out::Write(_))));

    // 3. Proposed network policy amendments in full-access: still prompts.
    let outs = run_case(
        json!({"runtimeMode": "full-access"}),
        json!({"proposedNetworkPolicyAmendments": [{"host": "example.com", "action": "allow"}]}),
    );
    assert!(
        json_events(&outs)
            .iter()
            .any(|e| e["type"] == "runtime_request.updated"
                && e["runtimeRequest"]["status"] == "pending")
    );

    // 4. Custom approvalPolicy override in full-access: still prompts.
    let outs = run_case(
        json!({"runtimeMode": "full-access", "approvalPolicy": "on-request"}),
        json!({}),
    );
    assert!(
        json_events(&outs)
            .iter()
            .any(|e| e["type"] == "runtime_request.updated"
                && e["runtimeRequest"]["status"] == "pending")
    );

    // 5. Custom sandboxPolicy override in full-access: still prompts.
    let outs = run_case(
        json!({"runtimeMode": "full-access", "sandboxPolicy": {"type": "readOnly"}}),
        json!({}),
    );
    assert!(
        json_events(&outs)
            .iter()
            .any(|e| e["type"] == "runtime_request.updated"
                && e["runtimeRequest"]["status"] == "pending")
    );

    // 6. Non-full-access mode: still prompts.
    let outs = run_case(json!({"runtimeMode": "approval-required"}), json!({}));
    assert!(
        json_events(&outs)
            .iter()
            .any(|e| e["type"] == "runtime_request.updated"
                && e["runtimeRequest"]["status"] == "pending")
    );
}

/// The last `turn_item.updated` for the native item `native`.
fn last_turn_item(outs: &[Out], native: &str) -> Value {
    outs.iter()
        .filter_map(|o| match o {
            Out::Event(e) => Some(serde_json::to_value(e).unwrap()),
            _ => None,
        })
        .rfind(|e| {
            e["type"] == "turn_item.updated" && e["turnItem"]["nativeItemRef"]["nativeId"] == native
        })
        .unwrap_or_else(|| panic!("no turn item for {native}"))["turnItem"]
        .clone()
}

/// Upstream `36f4801cb3`: a file change the user declined shows as declined, not stopped.
#[test]
fn a_declined_file_change_is_marked_declined() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let file_change = |status: &str| {
        json!({"type": "fileChange", "id": "f1", "status": status,
            "changes": [{"path": "a.txt", "kind": {"type": "add"}, "diff": "hi\n"}]})
    };
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "item/started", "params": {"threadId": "th", "turnId": "tu",
                "item": file_change("inProgress")}}),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
                "item": file_change("declined")}}),
        ],
    );
    let item = last_turn_item(&outs, "f1");
    assert_eq!(item["type"], "file_change");
    assert_eq!(item["status"], "cancelled");
    assert_eq!(item["toolNonExecutionKind"], "declined");
}

/// Upstream `cce3f8bccb`: a command Auto-review denied shows as declined, with the reviewer's
/// reason as its output.
#[test]
fn a_command_auto_review_denied_is_declined_with_its_reason() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "item/autoApprovalReview/completed", "params": {"threadId": "th",
                "turnId": "tu", "reviewId": "r1", "targetItemId": "c1", "decisionSource": "agent",
                "review": {"status": "denied", "riskLevel": "high",
                    "rationale": "  Deletes a directory of unknown contents. "}}}),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
                "item": {"type": "commandExecution", "id": "c1", "command": "npm test",
                    "status": "declined", "aggregatedOutput": null, "exitCode": null}}}),
        ],
    );
    let item = last_turn_item(&outs, "c1");
    assert_eq!(item["status"], "cancelled");
    assert_eq!(item["toolNonExecutionKind"], "declined");
    assert_eq!(
        item["output"],
        "Auto-review denied this command: Deletes a directory of unknown contents."
    );

    // An approved review leaves the command's own output alone.
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "item/autoApprovalReview/completed", "params": {"threadId": "th",
                "turnId": "tu", "targetItemId": "c1",
                "review": {"status": "approved", "rationale": "Safe."}}}),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
                "item": {"type": "commandExecution", "id": "c1", "command": "npm test",
                    "status": "completed", "aggregatedOutput": "ok\n", "exitCode": 0}}}),
        ],
    );
    let item = last_turn_item(&outs, "c1");
    assert_eq!(item["output"], "ok\n");
    assert!(item.get("toolNonExecutionKind").is_none(), "{item}");
}

/// Upstream `0a0389e517`: an async alert without questions stays apart from the final answer.
#[test]
fn an_async_alert_keeps_its_delivery_marker() {
    let mut mapper = Mapper::new(FixedEnv::default());
    turn_with_command(&mut mapper);
    let message = |id: &str, text: &str, delivery: Value| {
        json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "tu",
            "item": {"type": "agentMessage", "id": id, "text": text, "phase": "final_answer",
                "delivery": delivery, "questions": null}}})
    };
    let outs = feed(
        &mut mapper,
        &[
            message("alert", "I found an important detail.", json!("async")),
            message("final", "Here is the final answer.", Value::Null),
        ],
    );
    assert_eq!(last_turn_item(&outs, "alert")["delivery"], "async");
    assert!(
        last_turn_item(&outs, "final").get("delivery").is_none(),
        "the answer has no delivery marker"
    );
}

/// Runs one root turn on `th` with `frames` before its end, and returns the completed
/// `providerTurn`. `requested` is the model `turn/start` asks for.
fn completed_turn(
    mapper: &mut Mapper<FixedEnv>,
    turn: &str,
    requested: &str,
    frames: &[Value],
) -> Value {
    let mut start = turn_fixture("simple")["startTurn"][0].clone();
    start["modelSelection"]["model"] = json!(requested);
    mapper.begin_turn("th", &turn_input(&start));
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": turn, "startedAt": null}}));
    for frame in frames {
        let _ = mapper.handle(Inbound::from_value(frame.clone()));
    }
    let usage = json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "th",
        "turnId": turn, "tokenUsage": {
            "total": {"totalTokens": 12, "inputTokens": 10, "outputTokens": 2},
            "last": {"totalTokens": 12, "inputTokens": 10, "outputTokens": 2}}}});
    let _ = mapper.handle(Inbound::from_value(usage));
    let done = json!({"method": "turn/completed", "params": {"threadId": "th",
        "turn": {"id": turn, "status": "completed", "completedAt": 3}}});
    mapper
        .handle(Inbound::from_value(done))
        .iter()
        .find_map(|out| match out {
            Out::Event(event) => {
                let event = serde_json::to_value(event).unwrap();
                (event["providerTurn"]["status"] == "completed")
                    .then(|| event["providerTurn"].clone())
            }
            _ => None,
        })
        .expect("the completed provider turn")
}

fn assert_model(turn: &Value, model: &str) {
    assert_eq!(turn["model"], model, "{turn}");
    assert_eq!(turn["turnTokenUsage"]["models"], json!([model]), "{turn}");
}

fn rerouted(turn: &str, model: &str) -> Value {
    json!({"method": "model/rerouted", "params": {"threadId": "th", "turnId": turn, "toModel": model}})
}

fn settings(model: &str) -> Value {
    json!({"method": "thread/settings/updated", "params": {"threadId": "th",
        "threadSettings": {"model": model, "effort": null, "serviceTier": null}}})
}

#[test]
fn a_turn_without_model_notifications_names_the_loaded_else_the_requested_model() {
    let mut mapper = Mapper::new(FixedEnv::default());
    // An answer without a model: the turn's own request counts.
    mapper.root_thread_loaded("th", &json!({"thread": {"id": "th"}}));
    let turn = completed_turn(&mut mapper, "t1", "requested", &[]);
    assert_model(&turn, "requested");
    // A model Codex reports wins over the request, and stays for the next turn.
    mapper.root_thread_loaded("th", &json!({"thread": {"id": "th"}, "model": "loaded"}));
    for id in ["t2", "third"] {
        let turn = completed_turn(&mut mapper, id, "requested", &[]);
        assert_model(&turn, "loaded");
    }
    let turn = completed_turn(&mut mapper, "t4", "requested", &[settings("set")]);
    assert_model(&turn, "set");
}

#[test]
fn a_turn_with_no_model_anywhere_names_none() {
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.root_thread_loaded("th", &json!({"thread": {"id": "th"}, "model": null}));
    let turn = completed_turn(&mut mapper, "t1", " ", &[]);
    assert!(turn.get("model").is_none(), "{turn}");
    assert!(turn["turnTokenUsage"].get("models").is_none(), "{turn}");
    assert_eq!(turn["turnTokenUsage"]["inputTokens"], 10);
}

#[test]
fn a_rerouted_model_stays_until_codex_reports_another() {
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.root_thread_loaded("th", &json!({"thread": {"id": "th"}, "model": "asked"}));
    let turn = completed_turn(&mut mapper, "t1", "asked", &[rerouted("t1", "routed")]);
    assert_model(&turn, "routed");
    let turn = completed_turn(&mut mapper, "t2", "asked", &[]);
    assert_model(&turn, "routed");
    let turn = completed_turn(&mut mapper, "third", "asked", &[settings("set")]);
    assert_model(&turn, "set");
    let turn = completed_turn(&mut mapper, "t4", "asked", &[]);
    assert_model(&turn, "set");
}

/// `turn_failure_roundtrip`, Codex's half, through the whole mapper: Codex's error info and the account's own window
/// report decide the reason. A message, also one that names a reset time, a limit or an overload, changes nothing.
#[test]
fn turn_failure_roundtrip_keeps_codexs_structured_reason() {
    let status = |code: &str, status: Value| json!({code: {"httpStatusCode": status}});
    let messages = [
        "at capacity",
        "Limit reached. Try again at 3:00 PM.",
        "This user has reached their Subscription Sharing usage limit",
        "503 overloaded, please retry",
    ];
    for (info, spent, class, want) in [
        (
            json!("rateLimitExceeded"),
            false,
            Some("usage_limit"),
            "rate_limited",
        ),
        (
            json!("rateLimitExceeded"),
            true,
            Some("usage_limit"),
            "quota_exhausted",
        ),
        (
            json!("usageLimitExceeded"),
            false,
            Some("usage_limit"),
            "quota_exhausted",
        ),
        (json!("serverOverloaded"), true, None, "server_error"),
        (
            json!("contextWindowExceeded"),
            false,
            None,
            "context_exhausted",
        ),
        (json!("unauthorized"), false, None, "auth_failed"),
        (json!("badRequest"), false, None, "fatal"),
        (json!("other"), false, None, "unknown"),
        (Value::Null, false, None, "unknown"),
        (
            status("httpConnectionFailed", json!(503)),
            false,
            None,
            "server_error",
        ),
        (
            status("httpConnectionFailed", json!(401)),
            false,
            None,
            "auth_failed",
        ),
        (
            status("httpConnectionFailed", json!(400)),
            false,
            None,
            "fatal",
        ),
        (
            status("httpConnectionFailed", Value::Null),
            false,
            None,
            "transport_lost",
        ),
        (
            status("responseStreamDisconnected", Value::Null),
            false,
            None,
            "transport_lost",
        ),
        (
            status("responseStreamDisconnected", json!(429)),
            false,
            Some("usage_limit"),
            "rate_limited",
        ),
        (
            status("responseStreamDisconnected", json!(429)),
            true,
            Some("usage_limit"),
            "quota_exhausted",
        ),
        (
            status("responseTooManyFailedAttempts", json!(500)),
            false,
            None,
            "server_error",
        ),
        (
            status("responseTooManyFailedAttempts", Value::Null),
            false,
            None,
            "unknown",
        ),
    ] {
        for message in messages {
            for reported in [true, false] {
                let mut mapper = Mapper::new(FixedEnv::default());
                turn_with_command(&mut mapper);
                if spent {
                    // An allowance can be spent without a reset time.
                    mapper.update_limit(crate::status::account_limit(
                        &json!({"limitId": "codex", "individualLimit": {"remainingPercent": 0}}),
                    ));
                }
                let error = json!({"message": message, "codexErrorInfo": info});
                let mut frames = vec![
                    json!({"method": "turn/completed", "params": {"threadId": "th",
                    "turn": {"id": "tu", "status": "failed", "error": error.clone()}}}),
                ];
                if reported {
                    frames.insert(
                        0,
                        json!({"method": "error", "params": {"threadId": "th", "turnId": "tu",
                        "willRetry": false, "error": error}}),
                    );
                }
                let end = json_events(&feed(&mut mapper, &frames))
                    .into_iter()
                    .find(|event| event["type"] == "turn.terminal")
                    .unwrap();
                assert_eq!(
                    end["failure"]["reason"], want,
                    "{info} {message} {reported}"
                );
                if let Some(class) = class {
                    assert_eq!(end["failure"]["class"], class, "{info}");
                }
            }
        }
    }
}

/// `turn_failure_roundtrip`: the account's own report, with or without a reset time, says whether a window is spent.
#[test]
fn turn_failure_roundtrip_reads_a_spent_window_without_a_reset_time() {
    let of = |snapshot: Value| crate::status::account_limit(&snapshot);
    let at = 2_000_000_000_i64;
    let window = |used: i64, reset: Value| json!({"usedPercent": used, "resetsAt": reset});
    for (snapshot, spent, reset) in [
        (json!({}), false, false),
        (json!({"primary": window(99, json!(at))}), false, false),
        (json!({"primary": window(100, json!(at))}), true, true),
        (json!({"primary": window(100, Value::Null)}), true, false),
        (json!({"secondary": window(100, Value::Null)}), true, false),
        (
            json!({"primary": window(100, json!(at)), "secondary": window(100, Value::Null)}),
            true,
            false,
        ),
        (
            json!({"individualLimit": {"remainingPercent": 0}}),
            true,
            false,
        ),
        (
            json!({"individualLimit": {"remainingPercent": 1}}),
            false,
            false,
        ),
        (
            json!({"limitId": "other", "primary": window(100, Value::Null)}),
            false,
            false,
        ),
    ] {
        let limit = of(snapshot.clone());
        assert_eq!(
            (limit.spent, limit.reset.is_some()),
            (spent, reset),
            "{snapshot}"
        );
    }
}

/// A running turn shows its own growth of the thread's cumulative counts, once however often
/// Codex repeats them, and the end of the turn replaces it with the same counts, `complete`.
#[test]
fn a_running_turn_shows_what_it_used_so_far() {
    let mut mapper = Mapper::new(FixedEnv::default());
    mapper.root_thread_loaded("th", &json!({"thread": {"id": "th"}, "model": "loaded"}));
    let usage = |turn: &str, total: [u64; 4], last: [u64; 4]| {
        let counts = |[input, cached, output, reasoning]: [u64; 4]| {
            json!({"totalTokens": input + output, "inputTokens": input,
                "cachedInputTokens": cached, "outputTokens": output,
                "reasoningOutputTokens": reasoning})
        };
        json!({"method": "thread/tokenUsage/updated", "params": {"threadId": "th",
            "turnId": turn, "tokenUsage": {"total": counts(total), "last": counts(last)}}})
    };
    let turn_rows = |outs: &[Out]| -> Vec<Value> {
        outs.iter()
            .filter_map(|out| match out {
                Out::Event(event) => Some(serde_json::to_value(event).unwrap()),
                _ => None,
            })
            .filter(|event| event["type"] == "provider_turn.updated")
            .map(|event| event["providerTurn"].clone())
            .collect()
    };
    let begin = |mapper: &mut Mapper<FixedEnv>, turn: &str| {
        let start = turn_fixture("simple")["startTurn"][0].clone();
        mapper.begin_turn("th", &turn_input(&start));
        mapper.turn_start_result("th", &json!({"turn": {"id": turn, "startedAt": null}}))
    };
    let end = |turn: &str| {
        json!({"method": "turn/completed", "params": {"threadId": "th",
            "turn": {"id": turn, "status": "completed", "completedAt": 3}}})
    };

    let started = begin(&mut mapper, "t1");
    assert!(
        turn_rows(&started)
            .iter()
            .all(|row| row.get("turnTokenUsage").is_none())
    );
    // Counters that say nothing was used are no usage.
    let rows = turn_rows(&feed(&mut mapper, &[usage("t1", [0; 4], [0; 4])]));
    assert!(rows[0].get("turnTokenUsage").is_none(), "{}", rows[0]);
    let _ = feed(
        &mut mapper,
        &[usage("t1", [100, 60, 10, 4], [100, 60, 10, 4]), end("t1")],
    );

    let _ = begin(&mut mapper, "t2");
    let steps = [
        ([150, 90, 20, 9], [50, 30, 10, 5], [50, 30, 10, 5]),
        // The same notification again.
        ([150, 90, 20, 9], [50, 30, 10, 5], [50, 30, 10, 5]),
        ([230, 160, 45, 10], [80, 70, 25, 1], [130, 100, 35, 6]),
    ];
    let expected = |status: &str, [input, cached, output, reasoning]: [u64; 4]| {
        json!({"usageStatus": status, "usageScope": "main_agent", "hasSubagents": false,
            "models": ["loaded"], "inputTokens": input, "cachedInputTokens": cached,
            "outputTokens": output, "reasoningTokens": reasoning})
    };
    for (total, last, used) in steps {
        let rows = turn_rows(&feed(&mut mapper, &[usage("t2", total, last)]));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["status"], "running");
        assert_eq!(rows[0]["turnTokenUsage"], expected("partial", used));
        // The context size stays the last call's.
        assert_eq!(rows[0]["tokenUsage"]["inputTokens"], last[0]);
    }
    let rows = turn_rows(&feed(&mut mapper, &[end("t2")]));
    assert_eq!(rows.last().unwrap()["status"], "completed");
    assert_eq!(
        rows.last().unwrap()["turnTokenUsage"],
        expected("complete", [130, 100, 35, 6])
    );
}

// ---- realtime voice ---------------------------------------------------------------------------

/// A mapper with a call on root thread `th`, and the run input its voice turns get.
fn calling() -> (Mapper<FixedEnv>, TurnInput) {
    let ts: Value = turn_fixture("simple");
    let input = turn_input(&ts["startTurn"][0]);
    let mut mapper = Mapper::new(FixedEnv::default());
    let _ =
        mapper.remember_root_thread("th", conn_contract::to_json(&input.provider_thread), false);
    mapper.begin_voice("th");
    (mapper, input)
}

fn on(turn: &str, method: &str, mut params: Value) -> Value {
    params["threadId"] = json!("th");
    if method.starts_with("turn/") {
        params["turn"]["id"] = json!(turn);
    } else {
        params["turnId"] = json!(turn);
    }
    json!({"method": method, "params": params})
}

fn realtime_item(session: &str, id: &str, mut item: Value) -> Value {
    item["id"] = json!(id);
    item["realtimeSessionId"] = json!(session);
    json!({"method": "thread/realtime/item/completed", "params": {"threadId": "th", "item": item}})
}

fn said(session: &str, id: &str, role: &str, text: &str) -> Value {
    realtime_item(
        session,
        id,
        json!({"type": "transcriptSegment", "role": role, "text": text}),
    )
}

fn accepted(turn: &str, sources: Value) -> Value {
    realtime_item(
        "rt1",
        &format!("accept-{turn}"),
        json!({"type": "turnInputAccepted", "handoff_id": "h1", "mode": "start",
            "input": "<realtime_delegation>hidden instructions</realtime_delegation>",
            "input_item_id": "in1", "source_event_ids": sources, "turn_id": turn}),
    )
}

/// An Orbit `project-show` call of a voice turn, from start to end, and the turn's answer.
fn project_show(turn: &str) -> Vec<Value> {
    let tool = |status: &str, result: Value| {
        json!({"item": {"type": "mcpToolCall", "id": format!("tool-{turn}"), "server": "orbit",
            "tool": "project-show", "arguments": {"project": "synthetic"}, "status": status,
            "result": result}})
    };
    vec![
        on(
            turn,
            "item/completed",
            json!({"item": {"type": "userMessage", "id": format!("um-{turn}"),
            "content": [{"type": "text", "text": "<realtime_delegation>hidden instructions"}]}}),
        ),
        on(turn, "item/started", tool("inProgress", Value::Null)),
        on(
            turn,
            "item/completed",
            tool(
                "completed",
                json!({"content": [{"type": "text", "text": "synthetic project"}]}),
            ),
        ),
        on(
            turn,
            "item/agentMessage/delta",
            json!({"itemId": format!("m-{turn}"), "delta": "It is"}),
        ),
        on(
            turn,
            "item/completed",
            json!({"item": {"type": "agentMessage", "id": format!("m-{turn}"),
            "text": "It is synthetic.", "phase": "final_answer"}}),
        ),
    ]
}

fn turn_end(turn: &str, status: &str) -> Value {
    on(
        turn,
        "turn/completed",
        json!({"turn": {"status": status, "completedAt": 5}}),
    )
}

fn turn_begin(turn: &str) -> Value {
    on(
        turn,
        "turn/started",
        json!({"turn": {"status": "inProgress", "startedAt": 1}}),
    )
}

fn of_type<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["type"] == kind).collect()
}

/// The final state of each turn item of `kind` by id, in first-seen order.
fn rows<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    let mut rows: Vec<&Value> = Vec::new();
    for item in events
        .iter()
        .filter(|e| e["type"] == "turn_item.updated" && e["turnItem"]["type"] == kind)
        .map(|e| &e["turnItem"])
    {
        match rows.iter_mut().find(|row| row["id"] == item["id"]) {
            Some(row) => *row = item,
            None => rows.push(item),
        }
    }
    rows
}

/// A turn a call starts asks for one run and shows in it once, with its tool result, however
/// its frames repeat, overtake the run or outlive the call.
#[test]
fn realtime_handoff_once() {
    let (mut mapper, input) = calling();
    let run = input.run_id.as_str();
    // The words, the turn they start, its first frames: no run exists yet.
    let mut waiting = vec![
        said("rt1", "e1", "user", "show the project"),
        turn_begin("v1"),
    ];
    waiting.extend(project_show("v1"));
    waiting.push(turn_begin("v1"));
    waiting.push(accepted("v1", json!(["e1"])));
    let before = events(&feed(&mut mapper, &waiting));
    let asked = of_type(&before, "continuation.requested");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["delivery"], "voice");
    assert_eq!(asked[0]["notification"]["source"], json!({"kind": "voice"}));
    assert_eq!(of_type(&before, "message.updated").len(), 1);
    assert!(rows(&before, "user_message")[0]["runId"].is_null());
    assert!(of_type(&before, "provider_turn.updated").is_empty());

    // The call is hung up; the accepted work goes on and its run takes it.
    mapper.end_voice();
    let mut shown = events(&mapper.adopt_voice_turn("th", &input).expect("one waits"));
    assert!(mapper.adopt_voice_turn("th", &input).is_none());
    shown.extend(events(&feed(
        &mut mapper,
        &[turn_begin("v1"), turn_end("v1", "completed")],
    )));
    // Late and repeated frames change nothing.
    let late = feed(
        &mut mapper,
        &[
            turn_end("v1", "completed"),
            turn_begin("v1"),
            accepted("v1", json!(["e1"])),
        ],
    );
    assert!(events(&late).is_empty(), "{late:?}");

    let ends = of_type(&shown, "turn.terminal");
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0]["status"], "completed");
    let tools = rows(&shown, "dynamic_tool");
    assert_eq!(tools.len(), 1);
    assert_eq!(
        (&tools[0]["status"], &tools[0]["runId"]),
        (&json!("completed"), &json!(run))
    );
    assert_eq!(rows(&shown, "assistant_message").len(), 1);
    // The speech joins the run it started, in the row it already had.
    let speech = rows(&shown, "user_message");
    assert_eq!(speech.len(), 1);
    assert_eq!(speech[0]["id"], rows(&before, "user_message")[0]["id"]);
    assert_eq!(speech[0]["runId"], json!(run));
    let all = json!([before, shown]).to_string();
    assert!(!all.contains("hidden instructions"), "{all}");
    assert!(!mapper.thread_busy("th") && !mapper.voice_turn_waits());

    // The next text turn is an ordinary one on the same thread.
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "text", "startedAt": null}}));
    let text = events(&feed(&mut mapper, &[turn_end("text", "completed")]));
    assert_eq!(of_type(&text, "turn.terminal").len(), 1);
}

/// Voice turns beside other work, interrupted ones, and ones whose process or run goes away.
#[test]
fn realtime_handoff_once_among_other_turns() {
    // Two turns in a row: each gets its own run, and frames stay with their own turn.
    let (mut mapper, input) = calling();
    let mut frames = vec![
        turn_begin("v1"),
        turn_end("v1", "interrupted"),
        turn_begin("v2"),
    ];
    frames.extend(project_show("v2"));
    frames.push(turn_end("v2", "completed"));
    let asked = events(&feed(&mut mapper, &frames));
    assert_eq!(of_type(&asked, "continuation.requested").len(), 2);
    let first = events(&mapper.adopt_voice_turn("th", &input).unwrap());
    assert_eq!(of_type(&first, "turn.terminal")[0]["status"], "interrupted");
    assert!(rows(&first, "dynamic_tool").is_empty());
    let second = events(&mapper.adopt_voice_turn("th", &input).unwrap());
    assert_eq!(of_type(&second, "turn.terminal")[0]["status"], "completed");
    assert_eq!(rows(&second, "dynamic_tool").len(), 1);

    // A subagent's turn is no voice turn, and a text turn's own start is not taken.
    let (mut mapper, input) = calling();
    let child =
        json!({"method": "turn/started", "params": {"threadId": "child", "turn": {"id": "c1"}}});
    assert!(events(&feed(&mut mapper, &[child])).is_empty());
    mapper.end_voice();
    mapper.begin_turn("th", &input);
    let text = events(&feed(&mut mapper, &[turn_begin("t1")]));
    assert!(of_type(&text, "continuation.requested").is_empty());
    assert_eq!(of_type(&text, "provider_turn.updated").len(), 1);

    // A turn the call accepted may start only after the hang-up. It is still a voice turn,
    // also while a text turn starts.
    let (mut mapper, input) = calling();
    let _ = feed(&mut mapper, &[accepted("v1", json!([]))]);
    mapper.end_voice();
    mapper.begin_turn("th", &input);
    let outs = events(&feed(&mut mapper, &[turn_begin("v1")]));
    assert_eq!(of_type(&outs, "continuation.requested").len(), 1);
    assert!(of_type(&outs, "provider_turn.updated").is_empty());

    // The app-server dies before the run starts: the run ends failed instead of hanging.
    let (mut mapper, input) = calling();
    let _ = feed(&mut mapper, &[turn_begin("v1")]);
    let _ = mapper.on_exit(false, "The app-server exited.");
    let outs = events(&mapper.adopt_voice_turn("th", &input).unwrap());
    assert_eq!(of_type(&outs, "turn.terminal")[0]["status"], "failed");
    assert!(!mapper.thread_busy("th"));

    // No run takes it (Stop came first): it is stopped, shows nothing, and the next start waits
    // for its end.
    let (mut mapper, _) = calling();
    let _ = feed(&mut mapper, &[turn_begin("v1")]);
    let outs = mapper.drop_voice_turns();
    assert_eq!(
        outs,
        [Out::InterruptAbandoned {
            thread: "th".into(),
            turn: "v1".into()
        }]
    );
    assert!(mapper.abandoned_start_open());
    let mut rest = project_show("v1");
    rest.push(turn_end("v1", "interrupted"));
    assert!(events(&feed(&mut mapper, &rest)).is_empty());
    assert!(!mapper.abandoned_start_open());

    // More than Conn holds: the turn is stopped and its run says so.
    let (mut mapper, input) = calling();
    let _ = feed(&mut mapper, &[turn_begin("v1")]);
    let flood: Vec<Value> = (0..1100)
        .map(|n| {
            on(
                "v1",
                "item/completed",
                json!({"item": {"type": "agentMessage", "id": format!("m{n}"), "text": "x"}}),
            )
        })
        .collect();
    let stops = feed(&mut mapper, &flood)
        .into_iter()
        .filter(|o| matches!(o, Out::InterruptAbandoned { .. }))
        .count();
    assert_eq!(stops, 1);
    let _ = feed(&mut mapper, &[turn_end("v1", "interrupted")]);
    let outs = events(&mapper.adopt_voice_turn("th", &input).unwrap());
    assert_eq!(of_type(&outs, "turn.terminal")[0]["status"], "failed");
}

/// Speech without a turn: one message per committed segment. Equal words count by their ids,
/// and segments two handoffs name stay one message each.
#[test]
fn realtime_direct_tail_once() {
    let (mut mapper, input) = calling();
    let mut frames = vec![
        said("rt1", "e1", "user", "again"),
        said("rt1", "e1", "user", "again"),
        said("rt1", "e2", "user", "again"),
        said("rt1", "e3", "assistant", "a synthetic reply"),
        said("rt1", "e4", "assistant", "  "),
        realtime_item(
            "rt1",
            "f1",
            json!({"type": "frame",
            "channels": {"voice_transcript": {"role": "assistant", "text": "a synthetic reply"}}}),
        ),
        realtime_item(
            "rt1",
            "s1",
            json!({"type": "sessionInputSaved", "reason": "sessionEnd",
            "input": "<realtime_delegation>hidden", "input_item_id": "in", "source_event_ids": ["e1"]}),
        ),
        json!({"method": "thread/realtime/transcript/done",
            "params": {"threadId": "th", "role": "user", "text": "again"}}),
    ];
    // The same item id in a later call is other speech.
    frames.push(said("rt2", "e1", "user", "again"));
    let shown = events(&feed(&mut mapper, &frames));
    let texts = |events: &[Value]| -> Vec<String> {
        of_type(events, "message.updated")
            .iter()
            .map(|e| {
                format!(
                    "{}:{}",
                    e["message"]["role"].as_str().unwrap(),
                    e["message"]["text"].as_str().unwrap()
                )
            })
            .collect()
    };
    assert_eq!(
        texts(&shown),
        [
            "user:again",
            "user:again",
            "assistant:a synthetic reply",
            "user:again"
        ]
    );
    let ids: std::collections::HashSet<String> = of_type(&shown, "message.updated")
        .iter()
        .map(|e| e["message"]["id"].to_string())
        .collect();
    assert_eq!(ids.len(), 4);
    assert!(of_type(&shown, "continuation.requested").is_empty());
    assert!(!json!(shown).to_string().contains("hidden"));

    // Two handoffs that name the same words: the message joins one run and stays one row.
    let _ = feed(
        &mut mapper,
        &[
            turn_begin("v1"),
            accepted("v1", json!(["e2", "e3"])),
            turn_end("v1", "completed"),
            turn_begin("v2"),
            accepted("v2", json!(["e2"])),
            turn_end("v2", "completed"),
        ],
    );
    let mut linked = events(&mapper.adopt_voice_turn("th", &input).unwrap());
    linked.extend(events(&mapper.adopt_voice_turn("th", &input).unwrap()));
    assert_eq!(
        texts(&linked),
        ["user:again", "assistant:a synthetic reply"]
    );

    // The last words come after the call closed, and state stays bounded over a long call.
    mapper.end_voice();
    assert_eq!(
        texts(&events(&feed(
            &mut mapper,
            &[said("rt1", "e9", "user", "bye")]
        ))),
        ["user:bye"]
    );
    for n in 0..500 {
        let _ = feed(
            &mut mapper,
            &[said("rt3", &format!("n{n}"), "user", "word")],
        );
    }
    let (_, size) = mapper
        .state_sizes()
        .into_iter()
        .find(|(name, _)| *name == "voice")
        .unwrap();
    assert!(size <= 65 + 4, "voice state holds {size} entries");
}

/// Codex numbers a call's items afresh. Speech belongs to a handoff only when both are of the
/// same call, in whatever order and however late the receipts come.
#[test]
fn realtime_handoff_once_across_calls_with_the_same_item_ids() {
    let receipt = |session: &str, turn: &str| {
        let mut frame = accepted(turn, json!(["e1"]));
        frame["params"]["item"]["realtimeSessionId"] = json!(session);
        frame
    };
    /// The run of each utterance's latest row, by its text.
    fn runs(events: &[Value]) -> std::collections::BTreeMap<String, Value> {
        rows(events, "user_message")
            .iter()
            .map(|row| {
                (
                    row["text"].as_str().unwrap().to_owned(),
                    row["runId"].clone(),
                )
            })
            .collect()
    }
    for (receipt_a, receipt_b, late) in [
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (true, true, true),
        (false, true, true),
    ] {
        let (mut mapper, input) = calling();
        let mut second = input.clone();
        second.run_id = "run-b".into();
        let mut shown = events(&feed(
            &mut mapper,
            &[said("A", "e1", "user", "words of A"), turn_begin("va")],
        ));
        if receipt_a && !late {
            shown.extend(events(&feed(&mut mapper, &[receipt("A", "va")])));
        }
        shown.extend(events(&mapper.adopt_voice_turn("th", &input).unwrap()));
        shown.extend(events(&feed(&mut mapper, &[turn_end("va", "completed")])));
        mapper.end_voice();
        mapper.begin_voice("th");
        shown.extend(events(&feed(
            &mut mapper,
            &[said("B", "e1", "user", "words of B"), turn_begin("vb")],
        )));
        if receipt_b && !late {
            shown.extend(events(&feed(&mut mapper, &[receipt("B", "vb")])));
        }
        shown.extend(events(&mapper.adopt_voice_turn("th", &second).unwrap()));
        shown.extend(events(&feed(&mut mapper, &[turn_end("vb", "completed")])));
        if late {
            let mut receipts = vec![receipt("B", "vb")];
            if receipt_a {
                receipts.push(receipt("A", "va"));
            }
            shown.extend(events(&feed(&mut mapper, &receipts)));
        }
        let run = |accepted: bool, id: &str| if accepted { json!(id) } else { Value::Null };
        assert_eq!(
            runs(&shown),
            [
                (
                    "words of A".to_owned(),
                    run(receipt_a, input.run_id.as_str())
                ),
                ("words of B".to_owned(), run(receipt_b, "run-b")),
            ]
            .into(),
            "receipts: A {receipt_a}, B {receipt_b}, late {late}"
        );
    }
}

/// A failed voice turn keeps its status and classification, not Codex's words: they can quote
/// the signaling. That holds before and after its run took it, for its subagents, and when the
/// app-server dies. A text turn's failure still says what Codex said.
#[test]
fn realtime_handoff_once_failure_keeps_only_its_class() {
    let words = "synthetic-diagnostic a=ice-pwd:synthetic-quoted";
    let error = |info: Value| {
        json!({"message": format!("{words} 2/5"), "additionalDetails": words,
            "codexErrorInfo": info})
    };
    let failed = |turn: &str, info: Value| {
        let mut end = turn_end(turn, "failed");
        end["params"]["turn"]["error"] = error(info);
        end
    };
    let notice = |turn: &str, retry: bool, info: Value| {
        on(
            turn,
            "error",
            json!({"willRetry": retry, "error": error(info)}),
        )
    };
    let http = json!({"responseStreamDisconnected": {"httpStatusCode": 503, "detail": words}});
    for (info, code, class) in [
        (http, "responseStreamDisconnected", "provider_error"),
        (
            json!("usageLimitExceeded"),
            "usageLimitExceeded",
            "usage_limit",
        ),
    ] {
        for parked in [true, false] {
            let (mut mapper, input) = calling();
            let frames = [
                notice("v1", true, info.clone()),
                notice("v1", false, info.clone()),
                failed("v1", info.clone()),
            ];
            let mut shown = events(&feed(&mut mapper, &[turn_begin("v1")]));
            if parked {
                shown.extend(events(&feed(&mut mapper, &frames)));
            }
            shown.extend(events(&mapper.adopt_voice_turn("th", &input).unwrap()));
            if !parked {
                shown.extend(events(&feed(&mut mapper, &frames)));
            }
            let end = of_type(&shown, "turn.terminal")[0];
            assert_eq!(end["status"], "failed");
            assert_eq!(end["failure"]["code"], code);
            assert_eq!(end["failure"]["class"], class);
            assert!(
                rows(&shown, "error")
                    .iter()
                    .any(|row| row["retry"]["attempt"] == 2 && row["retry"]["maxAttempts"] == 5)
            );
            assert!(
                !json!(shown).to_string().contains("synthetic-"),
                "{shown:?}"
            );
        }
    }
    for parked in [true, false] {
        let (mut mapper, input) = calling();
        let mut shown = events(&feed(&mut mapper, &[turn_begin("v1")]));
        if parked {
            shown.extend(events(&mapper.on_exit(false, words)));
        }
        shown.extend(events(&mapper.adopt_voice_turn("th", &input).unwrap()));
        if !parked {
            // Its subagent dies with it.
            shown.extend(events(&feed(
                &mut mapper,
                &[
                    on(
                        "v1",
                        "item/started",
                        json!({"item": {"type": "subAgentActivity", "id": "a1",
                    "kind": "started", "agentThreadId": "child", "agentPath": "/root/helper"}}),
                    ),
                    json!({"method": "turn/started", "params": {"threadId": "child",
                    "turn": {"id": "c1", "status": "inProgress", "startedAt": 1}}}),
                    json!({"method": "error", "params": {"threadId": "child", "turnId": "c1",
                    "willRetry": true, "error": error(json!("other"))}}),
                ],
            )));
            shown.extend(events(&mapper.on_exit(false, words)));
        }
        let end = of_type(&shown, "turn.terminal")[0];
        assert_eq!(end["status"], "failed");
        assert_eq!(end["failure"]["code"], "codex_process_exited");
        assert!(
            !json!(shown).to_string().contains("synthetic-"),
            "{shown:?}"
        );
    }

    let (mut mapper, input) = calling();
    mapper.end_voice();
    mapper.begin_turn("th", &input);
    let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "t1", "startedAt": null}}));
    let text = events(&feed(&mut mapper, &[failed("t1", json!("other"))]));
    let end = of_type(&text, "turn.terminal")[0];
    assert!(
        end["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("synthetic-diagnostic")
    );
}

/// Whatever field of a voice turn's frames Codex puts its words in, they stop at the mapper:
/// codes, counters, tool and MCP errors, and what it says of a failed subagent.
#[test]
fn realtime_handoff_once_failure_lets_no_field_through() {
    let quoted = "synthetic0quoted0password";
    for parked in [true, false] {
        let (mut mapper, input) = calling();
        let error = |info: Value| {
            json!({"message": "a=rtpmap:111 opus/48000/2 synthetic-line",
            "additionalDetails": "synthetic-line", "codexErrorInfo": info,
            "misalignment": {"explanation": "synthetic-line"}})
        };
        let tool = json!({"item": {"type": "mcpToolCall", "id": "t", "server": "orbit",
            "tool": "project-show", "arguments": {}, "status": "failed", "result": null,
            "error": {"message": "synthetic-line"}}});
        let collab = |method: &str, states: Value| {
            on(
                "v1",
                method,
                json!({"item": {
            "type": "collabAgentToolCall", "id": "c", "tool": "spawnAgent", "status": "completed",
            "senderThreadId": "th", "receiverThreadIds": ["child"], "prompt": "help",
            "agentsStates": states}}),
            )
        };
        let mut failed = turn_end("v1", "failed");
        failed["params"]["turn"]["error"] = error(json!({quoted: {"httpStatusCode": 7777}}));
        let frames = [
            on("v1", "item/completed", tool),
            collab("item/started", json!({})),
            collab(
                "item/completed",
                json!({"child": {"status": "errored", "message": "synthetic-line"}}),
            ),
            on(
                "v1",
                "error",
                json!({"willRetry": true, "error": error(json!(quoted))}),
            ),
            on(
                "v1",
                "error",
                json!({"willRetry": false, "error": error(json!(quoted))}),
            ),
            failed,
        ];
        let mut shown = events(&feed(
            &mut mapper,
            &[
                json!({"method": "mcpServer/startupStatus/updated", "params": {"threadId": "th",
                "name": "helper", "status": "failed", "error": "synthetic-line"}}),
                turn_begin("v1"),
            ],
        ));
        if parked {
            shown.extend(events(&feed(&mut mapper, &frames)));
        }
        shown.extend(events(&mapper.adopt_voice_turn("th", &input).unwrap()));
        if !parked {
            shown.extend(events(&feed(&mut mapper, &frames)));
        }
        let all = json!(shown).to_string();
        for needle in ["synthetic", "48000", "7777"] {
            assert!(!all.contains(needle), "parked {parked}: {needle}: {all}");
        }
        assert_eq!(of_type(&shown, "turn.terminal")[0]["status"], "failed");
        assert_eq!(rows(&shown, "dynamic_tool")[0]["status"], "failed");
        assert!(all.contains("helper"), "the failed server is still named");
    }
}

/// A subagent of a voice turn may finish before the turn has its run.
#[test]
fn realtime_handoff_once_keeps_a_waiting_turns_subagent() {
    let (mut mapper, input) = calling();
    let child = |method: &str, status: &str| {
        json!({"method": method, "params": {"threadId": "child",
        "turn": {"id": "c1", "status": status, "startedAt": 1, "completedAt": 2}}})
    };
    let before = events(&feed(
        &mut mapper,
        &[
            turn_begin("v1"),
            on(
                "v1",
                "item/started",
                json!({"item": {"type": "subAgentActivity", "id": "a1",
            "kind": "started", "agentThreadId": "child", "agentPath": "/root/helper"}}),
            ),
            child("turn/started", "inProgress"),
            turn_end("v1", "completed"),
            json!({"method": "item/completed", "params": {"threadId": "child", "turnId": "c1",
            "item": {"type": "agentMessage", "id": "cm", "text": "done", "phase": "final_answer"}}}),
            child("turn/completed", "completed"),
        ],
    ));
    assert_eq!(of_type(&before, "continuation.requested").len(), 1);
    let shown = events(&mapper.adopt_voice_turn("th", &input).unwrap());
    let last = of_type(&shown, "subagent.updated").last().unwrap()["subagent"].clone();
    assert_eq!(
        (&last["status"], &last["result"]),
        (&json!("completed"), &json!("done"))
    );
    assert!(mapper.open_child_threads().is_empty());
}
