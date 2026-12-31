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

use conn_contract::{from_json, to_json};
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

/// A call without a turn, as Codex 0.180.0 reports it, then the thread's next text turn. Each
/// segment of the canonical timeline is one message and one turn item, whatever repeats it.
#[test]
fn realtime_direct_tail_once() {
    let mut mapper = Mapper::new(FixedEnv::default());
    let thread = json!({"id": "provider-thread:th", "appThreadId": "t1"});
    mapper.remember_root_thread("th", thread, false);
    let notify = |method: &str, params: Value| {
        let mut params = params;
        params["threadId"] = json!("th");
        json!({"method": format!("thread/realtime/{method}"), "params": params})
    };
    let segment = |session: &str, id: &str, role: &str, text: &str| {
        notify(
            "item/completed",
            json!({"item": {"id": id, "realtimeSessionId": session, "observedAtMs": 1_000,
                "type": "transcriptSegment", "role": role, "text": text}}),
        )
    };
    let bearer = "Use Bearer synthetic-bearer and sk-synthetic0123456789";
    let outs = feed(
        &mut mapper,
        &[
            segment("rt1", "i1", "user", bearer),
            segment("rt1", "i2", "assistant", "Yes. "),
            segment("rt1", "i2", "assistant", "Yes. "),
            segment("rt1", "i3", "assistant", "Yes. "),
            segment("rt2", "i3", "assistant", "Yes. "),
            segment("rt2", "i4", "assistant", " "),
            segment("rt2", "i5", "narrator", "HIDDEN"),
            notify(
                "item/completed",
                json!({"item": {"id": "i6", "realtimeSessionId": "rt2",
                    "type": "sessionInputSaved", "reason": "sessionEnd", "sourceEventIds": ["e"],
                    "inputItemId": "n1", "input": "<realtime_delegation>HIDDEN"}}),
            ),
            json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "saved",
                "item": {"type": "userMessage", "id": "n1", "content": [
                    {"type": "text", "text": "<realtime_delegation>HIDDEN"}]}}}),
        ],
    );
    let events = json_events(&outs);
    assert!(
        events.iter().all(|event| event["type"] == "speech"),
        "{events:?}"
    );
    assert!(!json!(events).to_string().contains("HIDDEN"));
    assert!(!json!(events).to_string().contains("synthetic"));

    // Stored by id, as the engine does.
    let mut stored = std::collections::BTreeMap::new();
    for event in &events {
        let item = &event["turnItem"];
        assert_eq!(event["message"]["id"], item["messageId"]);
        assert_eq!(event["message"]["text"], item["text"]);
        assert_eq!(event["message"]["threadId"], "t1");
        assert_eq!(item["providerThreadId"], "provider-thread:th");
        assert_eq!(item["completedAt"], "1970-01-01T00:00:01.000Z");
        let row = (
            item["type"].clone(),
            item["text"].clone(),
            item["runId"].clone(),
        );
        stored.insert(item["id"].as_str().unwrap().to_owned(), row);
    }
    let rows: Vec<_> = stored.into_values().collect();
    let yes = (json!("assistant_message"), json!("Yes."), Value::Null);
    let asked = json!("Use Bearer [REDACTED] and [REDACTED]");
    assert_eq!(
        rows,
        [
            (json!("user_message"), asked, Value::Null),
            yes.clone(),
            yes.clone(),
            yes
        ]
    );

    // The thread's next turn is an ordinary one.
    let ts: Value = turn_fixture("simple");
    mapper.begin_turn("th", &turn_input(&ts["startTurn"][0]));
    let outs = feed(
        &mut mapper,
        &[
            json!({"method": "turn/started", "params": {"threadId": "th", "turn": {"id": "tu"}}}),
            json!({"method": "turn/completed", "params": {"threadId": "th",
                "turn": {"id": "tu", "status": "completed"}}}),
        ],
    );
    assert!(
        event_types(&outs)
            .iter()
            .any(|kind| kind == "turn.terminal")
    );
}

/// A voice call on the root thread `th`, with the frames Codex 0.180.0 sends for a spoken request.
struct VoiceReplay {
    mapper: Mapper<FixedEnv>,
    input: TurnInput,
    /// Every event so far, as JSON.
    events: Vec<Value>,
    outs: Vec<Out>,
}

/// What a provider error, stderr or a call could leak. Synthetic.
const LEAKS: [&str; 5] = [
    "synthetic-diagnostic",
    "a=ice-pwd",
    "a=candidate",
    "v=0",
    "private.invalid",
];
const DIAGNOSTIC: &str = "synthetic-diagnostic https://private.invalid/v1/live v=0\r\na=ice-pwd:x\r\na=candidate:1 1 UDP";

impl VoiceReplay {
    fn new() -> Self {
        let mut mapper = Mapper::new(FixedEnv::default());
        let ts: Value = turn_fixture("simple");
        let input = turn_input(&ts["startTurn"][0]);
        let mut thread = to_json(&input.provider_thread);
        thread["appThreadId"] = json!("t1");
        mapper.remember_root_thread("th", thread, false);
        mapper.begin_call("th");
        Self {
            mapper,
            input,
            events: Vec::new(),
            outs: Vec::new(),
        }
    }

    fn keep(&mut self, outs: Vec<Out>) {
        self.events.extend(json_events(&outs));
        self.outs.extend(outs);
    }

    fn feed(&mut self, frames: &[Value]) {
        let outs = feed(&mut self.mapper, frames);
        self.keep(outs);
    }

    /// The input of the run that the engine makes for `turn`.
    fn run(&self, turn: &str, run: &str) -> TurnInput {
        let mut input = self.input.clone();
        input.run_id = run.into();
        input.attempt_id = format!("{run}:attempt:1").as_str().into();
        input.message.message_id = conn_provider::realtime::turn_message_id(turn)
            .as_str()
            .into();
        input.message.created_by = conn_contract::OrchestrationV2Actor::Agent;
        input.message.creation_source = conn_contract::OrchestrationV2CreationSource::Provider;
        input
    }

    fn take(&mut self, turn: &str, run: &str) {
        let input = self.run(turn, run);
        assert_eq!(input.message.voice_turn(), Some(turn));
        let outs = self.mapper.take_voice_turn(turn, &input);
        self.keep(outs.expect("the turn waits for its run"));
    }

    /// Conn starts a text and Codex answers that it runs as `turn`.
    fn text(&mut self, turn: &str, input: &TurnInput) {
        self.mapper.begin_turn("th", input);
        let answer = json!({"turn": {"id": turn, "startedAt": null}});
        let outs = self.mapper.turn_start_result("th", &answer);
        self.keep(outs);
    }

    /// The turns the engine was asked to run.
    fn asked(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter(|event| event["type"] == "continuation.requested")
            .map(|event| event["voiceTurn"].as_str().expect("a voice turn"))
            .collect()
    }

    fn of(&self, kind: &str) -> Vec<&Value> {
        self.events.iter().filter(|e| e["type"] == kind).collect()
    }

    /// The completed rows of one item type, by id as the store keeps them.
    fn stored(&self, kind: &str) -> Vec<Value> {
        let mut rows: Vec<(String, Value)> = Vec::new();
        for event in &self.events {
            let item = &event["turnItem"];
            if item["type"] != kind || item["status"] == "running" {
                continue;
            }
            let id = item["id"].as_str().expect("an id").to_owned();
            match rows.iter_mut().find(|(known, _)| *known == id) {
                Some((_, row)) => *row = item.clone(),
                None => rows.push((id, item.clone())),
            }
        }
        rows.into_iter().map(|(_, item)| item).collect()
    }

    fn statuses(&self) -> Vec<(String, String)> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        self.of("turn.terminal")
            .iter()
            .map(|t| (text(&t["providerTurnId"]), text(&t["status"])))
            .collect()
    }

    fn hides_everything(&self) {
        let shown = format!("{} {:?}", json!(self.events), self.outs);
        for leak in LEAKS {
            assert!(!shown.contains(leak), "{leak} is shown");
        }
        assert!(!shown.contains("realtime_delegation"), "wrapped copy");
    }
}

fn realtime(method: &str, item: Value) -> Value {
    json!({"method": format!("thread/realtime/{method}"), "params": {"threadId": "th", "item": item}})
}

fn spoken(id: &str, role: &str, text: &str) -> Value {
    realtime(
        "item/completed",
        json!({"id": id, "realtimeSessionId": "rt1", "observedAtMs": 1_000,
            "type": "transcriptSegment", "role": role, "text": text}),
    )
}

/// Codex took a request into `turn`: what the segments `sources` said.
fn accepted(turn: &str, mode: &str, sources: &[&str]) -> Value {
    realtime(
        "item/completed",
        json!({"id": format!("in-{turn}-{mode}"), "realtimeSessionId": "rt1",
            "type": "turnInputAccepted", "handoffId": "d1", "turnId": turn, "mode": mode,
            "sourceEventIds": sources, "inputItemId": format!("msg_input_{turn}"),
            "input": "<realtime_delegation>show the project</realtime_delegation>"}),
    )
}

fn handed_over() -> Value {
    realtime(
        "itemAdded",
        json!({"type": "handoff_request", "handoff_id": "d1", "item_id": "d1",
            "input_transcript": "show the project", "active_transcript": []}),
    )
}

fn started(turn: &str) -> Value {
    json!({"method": "turn/started", "params": {"threadId": "th",
        "turn": {"id": turn, "status": "inProgress", "startedAt": 1}}})
}

fn ended(turn: &str, status: &str, error: Value) -> Value {
    json!({"method": "turn/completed", "params": {"threadId": "th",
        "turn": {"id": turn, "status": status, "completedAt": 3, "error": error}}})
}

/// The wrapped request, Orbit's `project-show` and the answer.
fn worked(turn: &str) -> Vec<Value> {
    let item = |method: &str, item: Value| json!({"method": method, "params": {"threadId": "th", "turnId": turn, "item": item}});
    let tool = |status: &str, result: Value| {
        json!({"type": "mcpToolCall", "id": format!("{turn}-tool"), "server": "orbit",
            "tool": "project-show", "status": status, "arguments": {"project": "synthetic"},
            "result": result, "error": null})
    };
    vec![
        item(
            "item/completed",
            json!({"type": "userMessage", "id": format!("{turn}-in"), "clientId": null, "content": [
                {"type": "text", "text": "<realtime_delegation>show the project</realtime_delegation>"}]}),
        ),
        item("item/started", tool("inProgress", Value::Null)),
        item(
            "item/completed",
            tool(
                "completed",
                json!({"content": [{"type": "text", "text": "Project synthetic"}]}),
            ),
        ),
        item(
            "item/completed",
            json!({"type": "agentMessage", "id": format!("{turn}-answer"),
                "text": "It is synthetic.", "phase": "final_answer"}),
        ),
    ]
}

/// A spoken request starts one turn that nobody asked for. It gets one run, and with it one tool
/// result and one answer. What was said is history once, however many copies Codex makes. Text goes
/// on as usual after the call.
#[test]
fn realtime_handoff_once() {
    // `turnInputAccepted` may come before the turn, while it waits, after its run took it, or never.
    for accept in ["before", "parked", "taken", "never"] {
        let mut call = VoiceReplay::new();
        let accept_at = |call: &mut VoiceReplay, at: &str| {
            if accept == at {
                call.feed(&[accepted("v1", "start", &["s1", "s2"])]);
            }
        };
        call.feed(&[spoken("s1", "user", "Show the project.")]);
        accept_at(&mut call, "before");
        call.feed(&[handed_over(), started("v1")]);
        assert!(call.mapper.thread_busy("th"), "no text starts beside it");
        let mut work = worked("v1").into_iter();
        // The first frames come before the run does.
        call.feed(&[work.next().unwrap(), work.next().unwrap()]);
        accept_at(&mut call, "parked");
        // This segment completes only now. It is stored at once, without the run.
        call.feed(&[spoken("s2", "assistant", "On it."), started("v1")]);
        assert_eq!(call.asked(), ["v1"]);
        assert_eq!(call.of("speech").len(), 2);
        assert_eq!(call.of("turn_item.updated").len(), 0, "the rest waits");
        call.take("v1", "voice-run");
        accept_at(&mut call, "taken");
        call.feed(&work.collect::<Vec<_>>());
        call.feed(&[
            // The hang-up completes the last words, and saves what no turn has seen.
            spoken("s2", "assistant", "On it."),
            spoken("s3", "user", "Thanks."),
            realtime(
                "item/completed",
                json!({"id": "saved", "realtimeSessionId": "rt1", "type": "sessionInputSaved",
                    "reason": "sessionEnd", "sourceEventIds": ["s3"], "inputItemId": "n",
                    "input": "<realtime_delegation>Thanks.</realtime_delegation>"}),
            ),
            ended("v1", "completed", Value::Null),
        ]);

        // Late and repeated frames bring nothing back.
        let done = call.events.len();
        call.feed(&[started("v1"), accepted("v1", "start", &["s1", "s2"])]);
        call.feed(&worked("v1"));
        call.feed(&[ended("v1", "completed", Value::Null)]);
        assert_eq!(call.events.len(), done, "{accept}");
        assert!(!call.mapper.thread_busy("th"), "{accept}");

        assert_eq!(call.asked(), ["v1"], "{accept}");
        let tools = call.stored("dynamic_tool");
        assert_eq!(tools.len(), 1, "{accept}");
        assert_eq!(tools[0]["runId"], "voice-run");
        assert_eq!(tools[0]["toolName"], "orbit.project-show");
        assert!(tools[0]["output"].to_string().contains("Project synthetic"));
        let said: Vec<Value> = call
            .stored("user_message")
            .iter()
            .chain(&call.stored("assistant_message"))
            .map(|item| json!([item["text"], item["runId"]]))
            .collect();
        assert_eq!(
            said,
            [
                json!(["Show the project.", null]),
                json!(["Thanks.", null]),
                json!(["On it.", null]),
                json!(["It is synthetic.", "voice-run"]),
            ],
            "{accept}"
        );
        assert_eq!(call.statuses().len(), 1);
        assert_eq!(call.statuses()[0].1, "completed");
        call.hides_everything();
        assert!(
            !call.outs.iter().any(|out| !matches!(out, Out::Event(_))),
            "Codex is told nothing: {:?}",
            call.outs
        );

        // Typed text takes the next turn.
        let mut text = call.input.clone();
        text.run_id = "text-run".into();
        call.text("t1", &text);
        call.feed(&[started("t1"), ended("t1", "completed", Value::Null)]);
        assert_eq!(call.asked(), ["v1"]);
        assert_eq!(call.statuses().len(), 2);
        let last = call.of("provider_turn.updated").pop().unwrap()["providerTurn"].clone();
        assert_eq!(last["runAttemptId"], json!(text.attempt_id));
    }
}

/// Two requests, a goal, a subagent's turns and typed text around a voice turn: each turn ends once,
/// in the run it belongs to.
#[test]
fn realtime_handoff_once_among_other_turns() {
    // The second request starts and ends before the first one's run comes.
    let mut call = VoiceReplay::new();
    call.feed(&[handed_over(), started("v1")]);
    call.feed(&worked("v1"));
    call.feed(&[
        ended("v1", "completed", Value::Null),
        handed_over(),
        started("v2"),
        // A third joins the running turn.
        accepted("v2", "steer", &["s9"]),
        ended("v2", "interrupted", Value::Null),
    ]);
    assert_eq!(call.asked(), ["v1"], "one at a time");
    call.take("v1", "run-1");
    assert_eq!(call.asked(), ["v1", "v2"]);
    let at = |kind: &str| call.events.iter().rposition(|e| e["type"] == kind).unwrap();
    assert!(
        at("continuation.requested") < at("turn.terminal"),
        "the next run is asked for before this one ends"
    );
    assert!(call.mapper.thread_busy("th"));
    call.take("v2", "run-2");
    let ends: Vec<_> = call.statuses().into_iter().map(|(_, s)| s).collect();
    assert_eq!(ends, ["completed", "interrupted"]);
    assert_eq!(call.stored("dynamic_tool").len(), 1);
    assert!(!call.mapper.thread_busy("th"));

    // A subagent that the turn spawned works while the turn waits for its run.
    let mut call = VoiceReplay::new();
    let child = |method: &str, turn: Value| json!({"method": method, "params": {"threadId": "ch", "turn": turn}});
    call.feed(&[
        started("v1"),
        json!({"method": "item/started", "params": {"threadId": "th", "turnId": "v1", "item":
            {"type": "subAgentActivity", "id": "a1", "kind": "started", "agentThreadId": "ch",
                "agentPath": "/root/helper"}}}),
        child(
            "turn/started",
            json!({"id": "c1", "status": "inProgress", "startedAt": 1}),
        ),
        child(
            "turn/completed",
            json!({"id": "c1", "status": "completed", "completedAt": 2}),
        ),
        ended("v1", "completed", Value::Null),
    ]);
    assert_eq!(call.asked(), ["v1"]);
    call.take("v1", "run-1");
    assert_eq!(call.statuses().len(), 1);
    let tasks = call.of("subagent.updated");
    assert_eq!(tasks.last().unwrap()["subagent"]["status"], "completed");
    assert_eq!(tasks.last().unwrap()["subagent"]["runId"], "run-1");
    assert!(call.mapper.open_turns().is_empty());

    // Text whose start is under way keeps its turn. A turn Codex says is the call's stays the call's.
    let mut call = VoiceReplay::new();
    let mut text = call.input.clone();
    text.run_id = "text-run".into();
    call.mapper.begin_turn("th", &text);
    call.feed(&[accepted("v1", "start", &["s1"]), started("v1")]);
    assert!(call.asked().is_empty(), "the start may turn out to be it");
    assert_eq!(call.of("provider_turn.updated").len(), 0);
    // Codex put the text into that very turn, so the text's run is its one run.
    let outs = call
        .mapper
        .turn_start_result("th", &json!({"turn": {"id": "v1", "startedAt": null}}));
    call.keep(outs);
    call.feed(&[ended("v1", "completed", Value::Null)]);
    assert_eq!(call.statuses().len(), 1);
    assert!(call.asked().is_empty());
    assert!(!call.mapper.thread_busy("th"));

    // The request's turn came and went before the text got its own. Codex may name it or not.
    for named in [true, false] {
        let mut call = VoiceReplay::new();
        call.mapper.begin_turn("th", &text);
        if named {
            call.feed(&[accepted("v1", "start", &["s1"])]);
        }
        call.feed(&[started("v1")]);
        call.feed(&worked("v1"));
        call.feed(&[ended("v1", "completed", Value::Null), started("t1")]);
        assert!(call.events.is_empty(), "{:?}", call.events);
        let outs = call
            .mapper
            .turn_start_result("th", &json!({"turn": {"id": "t1", "startedAt": null}}));
        call.keep(outs);
        assert_eq!(call.asked(), ["v1"], "now it is another turn's");
        // The text's run does not wait for the request's, which queues behind it.
        call.feed(&[ended("t1", "completed", Value::Null)]);
        assert_eq!(call.statuses().len(), 1);
        assert!(call.stored("dynamic_tool").is_empty());
        call.take("v1", "voice-run");
        assert_eq!(call.statuses().len(), 2);
        assert_eq!(call.stored("dynamic_tool")[0]["runId"], "voice-run");
        assert!(!call.mapper.thread_busy("th"));
    }

    // The start comes to nothing: the request's turn still gets its run.
    let mut call = VoiceReplay::new();
    call.mapper.begin_turn("th", &text);
    call.feed(&[started("v1")]);
    call.mapper.abandon_turn("th");
    let mut outs = Vec::new();
    call.mapper.ask_for_run(&mut outs);
    call.keep(outs);
    assert_eq!(call.asked(), ["v1"]);

    // After the call, only typed text and what Conn starts runs.
    let mut call = VoiceReplay::new();
    call.feed(&[handed_over()]);
    call.mapper.end_call("th");
    call.feed(&[handed_over()]);
    call.mapper.begin_turn("th", &text);
    call.feed(&[started("t1"), ended("t1", "completed", Value::Null)]);
    assert!(call.asked().is_empty(), "typed text is no spoken request");
    assert_eq!(call.statuses().len(), 1);

    // Codex continues the goal that a voice turn set, in that turn's run.
    let mut call = VoiceReplay::new();
    let goal = |status: &str| {
        json!({"method": "thread/goal/updated", "params": {"threadId": "th", "turnId": null, "goal":
            {"threadId": "th", "objective": "o", "status": status, "tokenBudget": null,
                "tokensUsed": 0, "timeUsedSeconds": 0, "createdAt": 1, "updatedAt": 1}}})
    };
    call.feed(&[started("v1")]);
    call.take("v1", "run-1");
    call.feed(&[
        goal("active"),
        ended("v1", "completed", Value::Null),
        started("g2"),
        goal("complete"),
        ended("g2", "completed", Value::Null),
    ]);
    assert_eq!(call.asked(), ["v1"]);
    assert_eq!(call.statuses().len(), 1);
    // Without a call, a turn nobody asked for is none of Conn's.
    let mut quiet = Mapper::new(FixedEnv::default());
    quiet.remember_root_thread("th", json!({"id": "pt", "appThreadId": "t1"}), false);
    assert!(json_events(&feed(&mut quiet, &[started("x")])).is_empty());
}

/// A voice turn that fails says what kind of failure it was, and nothing of what Codex, its stderr
/// or the call said, whether its run had come or not.
#[test]
fn realtime_handoff_once_keeps_diagnostics_out() {
    let error = |info: Value| json!({"message": DIAGNOSTIC, "additionalDetails": DIAGNOSTIC, "codexErrorInfo": info});
    let notice = |retry: bool, info: Value| json!({"method": "error", "params": {"threadId": "th", "turnId": "v1", "willRetry": retry, "error": error(info)}});
    let broken = json!({"method": "mcpServer/startupStatus/updated", "params": {"threadId": "th",
        "name": "orbit", "status": "failed", "error": DIAGNOSTIC}});
    for parked in [true, false] {
        for (info, class, code) in [
            (json!("badRequest"), "provider_error", json!("badRequest")),
            (
                json!("usageLimitExceeded"),
                "usage_limit",
                json!("usageLimitExceeded"),
            ),
            (
                json!({"responseStreamDisconnected": {"httpStatusCode": 502}}),
                "provider_error",
                json!("responseStreamDisconnected"),
            ),
            (json!(DIAGNOSTIC), "provider_error", Value::Null),
        ] {
            let mut call = VoiceReplay::new();
            call.feed(&[started("v1")]);
            if !parked {
                call.take("v1", "run-1");
            }
            call.feed(&[
                broken.clone(),
                notice(true, info.clone()),
                notice(false, info.clone()),
                ended("v1", "failed", error(info.clone())),
            ]);
            if parked {
                call.take("v1", "run-1");
            }
            let end = call.of("turn.terminal").pop().unwrap().clone();
            assert_eq!(end["status"], "failed");
            assert_eq!(end["failure"]["class"], class);
            assert_eq!(end["failure"]["code"], code);
            assert!(end["failure"]["reason"].is_string());
            assert!(!call.stored("error").is_empty(), "the retry shows");
            call.hides_everything();
        }

        // The process ends with the turn open.
        let mut call = VoiceReplay::new();
        call.feed(&[started("v1")]);
        if !parked {
            call.take("v1", "run-1");
        }
        call.feed(&worked("v1")[..2]);
        let outs = call.mapper.on_exit(false, DIAGNOSTIC);
        call.keep(outs);
        if parked {
            assert!(call.statuses().is_empty(), "its run hears of the end");
            call.take("v1", "run-1");
        }
        let end = call.of("turn.terminal").pop().unwrap().clone();
        assert_eq!(end["status"], "failed");
        assert_eq!(end["failure"]["code"], "codex_process_exited");
        assert_eq!(end["failure"]["reason"], "process_exited");
        assert_eq!(call.of("turn.terminal").len(), 1);
        assert_eq!(call.stored("dynamic_tool")[0]["status"], "failed");
        assert!(!call.mapper.thread_busy("th"));
        call.hides_everything();
    }

    // A failure of typed text still says what Codex said.
    let mut call = VoiceReplay::new();
    let text = call.input.clone();
    call.text("t1", &text);
    call.feed(&[
        started("t1"),
        ended(
            "t1",
            "failed",
            json!({"message": "Too big.", "codexErrorInfo": "badRequest"}),
        ),
    ]);
    let end = call.of("turn.terminal").pop().unwrap().clone();
    assert_eq!(end["failure"]["message"], "Too big.");
}

/// A turn whose run never comes is stopped, and so is one that writes without end meanwhile. The
/// thread is free once Codex ends it.
#[test]
fn realtime_handoff_once_stops_a_turn_without_a_run() {
    let mut call = VoiceReplay::new();
    call.feed(&[started("v1")]);
    call.feed(&worked("v1"));
    let outs = call.mapper.refuse_voice_turn("other");
    assert!(outs.is_empty());
    let outs = call.mapper.refuse_voice_turn("v1");
    let stop = Out::InterruptAbandoned {
        thread: "th".into(),
        turn: "v1".into(),
    };
    assert_eq!(outs, std::slice::from_ref(&stop));
    assert!(call.mapper.abandoned_start_open(), "text waits for its end");
    call.feed(&[ended("v1", "interrupted", Value::Null)]);
    assert!(!call.mapper.abandoned_start_open());
    assert!(!call.mapper.thread_busy("th"));
    assert!(call.stored("dynamic_tool").is_empty());

    let mut call = VoiceReplay::new();
    call.feed(&[started("v1")]);
    let delta = json!({"method": "item/agentMessage/delta", "params": {"threadId": "th", "turnId": "v1", "itemId": "m", "delta": "x"}});
    let other = json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "v1", "item": {"type": "other", "id": "o"}}});
    call.feed(&vec![delta; 5_000]);
    call.feed(&vec![other; 10_000]);
    let held = |call: &VoiceReplay| {
        let sizes = call.mapper.state_sizes();
        sizes.iter().find(|(name, _)| *name == "voice").unwrap().1
    };
    assert!(held(&call) < 10, "{}", held(&call));
    assert_eq!(call.outs.iter().filter(|out| **out == stop).count(), 1);
    call.feed(&[ended("v1", "interrupted", Value::Null)]);
    call.take("v1", "run-1");
    assert_eq!(call.statuses()[0].1, "failed");
    assert!(!call.mapper.thread_busy("th"));
}

/// A tool call or a subagent that fails in a spoken request says that it failed. What it said when it
/// did stays out of its items. What succeeds is shown as it is.
#[test]
fn realtime_handoff_once_keeps_tool_and_child_errors_out() {
    let item = |item: Value| json!({"method": "item/completed", "params": {"threadId": "th", "turnId": "v1", "item": item}});
    let mcp = |id: &str, status: &str, result: Value, error: Value| {
        item(
            json!({"type": "mcpToolCall", "id": id, "server": "orbit", "tool": "project-show",
            "status": status, "arguments": {}, "result": result, "error": error}),
        )
    };
    let text = |text: &str| json!([{"type": "text", "text": text}]);
    let collab = |id: &str, tool: &str, children: Value, states: Value| {
        item(
            json!({"type": "collabAgentToolCall", "id": id, "tool": tool, "status": "completed",
            "senderThreadId": "th", "receiverThreadIds": children, "prompt": "look",
            "agentsStates": states}),
        )
    };
    let child = |method: &str, id: &str, status: &str| {
        json!({"method": method, "params": {"threadId": id,
        "turn": {"id": format!("{id}-t"), "status": status, "startedAt": 1, "completedAt": 2}}})
    };
    for parked in [true, false] {
        let mut call = VoiceReplay::new();
        call.feed(&[started("v1")]);
        if !parked {
            call.take("v1", "run-1");
        }
        call.feed(&[
            mcp(
                "ok",
                "completed",
                json!({"content": text("Project synthetic"), "structuredContent": null}),
                Value::Null,
            ),
            mcp("a", "failed", Value::Null, json!({"message": DIAGNOSTIC})),
            mcp(
                "b",
                "failed",
                json!({"content": text(DIAGNOSTIC)}),
                json!({"message": DIAGNOSTIC}),
            ),
            mcp(
                "c",
                "failed",
                json!({"content": text(DIAGNOSTIC), "isError": true}),
                Value::Null,
            ),
            item(
                json!({"type": "dynamicToolCall", "id": "d", "tool": "show", "status": "failed",
                "arguments": {}, "success": false,
                "contentItems": [{"type": "inputText", "text": DIAGNOSTIC}]}),
            ),
            collab("s1", "spawnAgent", json!(["good"]), json!({})),
            collab("s2", "spawnAgent", json!(["bad"]), json!({})),
            collab("s3", "spawnAgent", json!(["gone"]), json!({})),
            child("turn/started", "good", "inProgress"),
            child("turn/started", "bad", "inProgress"),
            collab(
                "w1",
                "wait",
                json!([]),
                json!({
                    "good": {"status": "completed", "message": "Found it."},
                    "bad": {"status": "errored", "message": DIAGNOSTIC},
                    "gone": {"status": "notFound", "message": DIAGNOSTIC},
                }),
            ),
            ended("v1", "completed", Value::Null),
            child("turn/completed", "good", "completed"),
            child("turn/completed", "bad", "failed"),
        ]);
        if parked {
            call.take("v1", "run-1");
        }
        let tools: Vec<_> = call
            .stored("dynamic_tool")
            .iter()
            .map(|tool| (tool["status"].clone(), tool["output"].clone()))
            .collect();
        assert_eq!(tools.len(), 5);
        assert_eq!(tools[0].0, "completed");
        assert_eq!(tools[0].1["content"], text("Project synthetic"));
        for (status, output) in &tools[1..] {
            assert_eq!(status, "failed");
            assert_eq!(*output, json!({"error": "The tool call failed."}));
        }
        let mut children: Vec<_> = call
            .stored("subagent")
            .iter()
            .map(|child| json!([child["status"], child["result"]]))
            .collect();
        children.sort_by_key(Value::to_string);
        let failed = json!(["failed", "The subagent failed."]);
        assert_eq!(
            children,
            [json!(["completed", "Found it."]), failed.clone(), failed],
            "{parked}"
        );
        call.hides_everything();
    }
    // Typed text still shows why a tool failed.
    let mut call = VoiceReplay::new();
    let typed = call.input.clone();
    call.text("v1", &typed);
    call.feed(&[
        started("v1"),
        mcp(
            "a",
            "failed",
            Value::Null,
            json!({"message": "No such project."}),
        ),
    ]);
    let tool = &call.stored("dynamic_tool")[0];
    assert_eq!(tool["output"], json!({"error": "No such project."}));
}

/// Whose error it is does not matter, only where it is told: a voice turn that waits for a subagent
/// of an earlier typed turn, a typed turn that a spoken request joined, and what goes on for either
/// after an overloaded model keep it out as well.
#[test]
fn realtime_handoff_once_keeps_errors_out_of_joined_work() {
    let item = |turn: &str, item: Value| json!({"method": "item/completed", "params": {"threadId": "th", "turnId": turn, "item": item}});
    let collab = |turn: &str, tool: &str, children: Value, states: Value| {
        item(
            turn,
            json!({"type": "collabAgentToolCall", "id": format!("{turn}-{tool}"), "tool": tool,
                "status": "completed", "senderThreadId": "th", "receiverThreadIds": children,
                "prompt": "look", "agentsStates": states}),
        )
    };
    let broken = |turn: &str, id: &str| {
        item(
            turn,
            json!({"type": "mcpToolCall", "id": id, "server": "orbit", "tool": "project-show",
                "status": "failed", "arguments": {}, "result": null, "error": {"message": DIAGNOSTIC}}),
        )
    };
    for parked in [true, false] {
        let mut call = VoiceReplay::new();
        let typed = call.input.clone();
        call.text("t1", &typed);
        call.feed(&[
            started("t1"),
            collab("t1", "spawnAgent", json!(["early"]), json!({})),
            ended("t1", "completed", Value::Null),
            started("v1"),
        ]);
        if !parked {
            call.take("v1", "run-1");
        }
        let states = json!({"early": {"status": "errored", "message": DIAGNOSTIC}});
        call.feed(&[
            collab("v1", "wait", json!([]), states),
            ended("v1", "completed", Value::Null),
        ]);
        if parked {
            call.take("v1", "run-1");
        }
        let child = call.stored("subagent").pop().unwrap();
        assert_eq!(child["status"], "failed");
        assert_eq!(child["result"], "The subagent failed.", "{parked}");
        call.hides_everything();
    }

    // The request joins typed text: Codex shows it as the turn's own input.
    let mut call = VoiceReplay::new();
    let typed = call.input.clone();
    call.text("t1", &typed);
    call.feed(&[
        started("t1"),
        worked("t1").remove(0),
        broken("t1", "a"),
        ended(
            "t1",
            "failed",
            json!({"message": DIAGNOSTIC, "codexErrorInfo": "serverOverloaded"}),
        ),
    ]);
    assert_eq!(call.statuses()[0].1, "failed");
    call.hides_everything();

    // Conn goes on with such a turn on a new one.
    let mut call = VoiceReplay::new();
    call.text("t1", &typed);
    call.feed(&[started("t1"), worked("t1").remove(0)]);
    let failed = json!({"threadId": "th", "turn": {"id": "t1", "status": "failed", "completedAt": 3,
        "error": {"message": DIAGNOSTIC, "codexErrorInfo": "serverOverloaded"}}});
    let next = json!({"turn": {"id": "t2", "startedAt": null}});
    let outs = call
        .mapper
        .hand_over_capacity("t1", &failed, "th", &typed, &next);
    call.keep(outs);
    call.feed(&[
        broken("t2", "b"),
        ended(
            "t2",
            "failed",
            json!({"message": DIAGNOSTIC, "codexErrorInfo": "badRequest"}),
        ),
    ]);
    let end = call.of("turn.terminal").pop().unwrap().clone();
    assert_eq!(end["failure"]["code"], "badRequest");
    call.hides_everything();
}
