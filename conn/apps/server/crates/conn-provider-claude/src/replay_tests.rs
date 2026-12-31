//! Recorded CLI output through the mapper, compared with what `ClaudeAdapterV2` (TS) emitted for
//! the same lines. Runs without the CLI and without network.
//!
//! The TS events were captured by feeding the same transcripts through the adapter's own test
//! harness (`makeWakeHarness` in `ClaudeAdapterV2.test.ts`, TestClock at epoch 0), with the
//! same thread, run, attempt and node ids used here.

use conn_contract::{from_json, to_json};
use conn_provider::{ProviderEvent, RuntimeRequestResponse, TurnInput, TurnMessage};
use serde_json::{Value, json};

use crate::DRIVER;
use crate::ids::{self, FixedEnv};
use crate::mapper::{Mapper, Out};
use crate::protocol::Inbound;
use crate::testdata;

const THREAD: &str = "thread-claude-wake";
const SESSION: &str = "provider-session-claude-wake";

struct Replay {
    events: Vec<Value>,
    writes: Vec<Value>,
    skipped: Vec<String>,
}

fn provider_thread(native: &str) -> Value {
    json!({
        "id": ids::provider_thread_id(DRIVER, native), "driver": "claudeAgent",
        "providerInstanceId": "claudeAgent", "providerSessionId": SESSION,
        "appThreadId": THREAD, "ownerNodeId": null,
        "nativeThreadRef": {"driver": "claudeAgent", "nativeId": native, "strength": "strong"},
        "nativeConversationHeadRef": null, "status": "idle", "firstRunOrdinal": null,
        "lastRunOrdinal": null, "handoffIds": [], "forkedFrom": null,
        "createdAt": "1970-01-01T00:00:00.000Z", "updatedAt": "1970-01-01T00:00:00.000Z",
    })
}

fn turn_input(n: u32, thread: &Value, text: &str, runtime_mode: &str) -> TurnInput {
    let attempt = format!("attempt-{n}");
    TurnInput {
        context_window: None,
        native_thread_has_turns: None,
        restart_continuation_of_run_id: None,
        app_context: vec![],
        app_thread: from_json(json!({
            "createdBy": "user", "creationSource": "web", "id": THREAD, "projectId": "project-thread-claude-wake",
            "title": "Claude attachment test", "providerInstanceId": "claudeAgent",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-4-6"},
            "runtimeMode": runtime_mode, "interactionMode": "default", "branch": null,
            "worktreePath": null, "activeProviderThreadId": null,
            "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": THREAD},
            "forkedFrom": null, "createdAt": "1970-01-01T00:00:00.000Z",
            "updatedAt": "1970-01-01T00:00:00.000Z", "archivedAt": null,
        }))
        .unwrap(),
        thread_id: THREAD.into(),
        run_id: format!("run-{attempt}").as_str().into(),
        run_ordinal: 1,
        provider_turn_ordinal: n,
        attempt_id: attempt.as_str().into(),
        root_node_id: format!("node-{attempt}").as_str().into(),
        provider_thread: from_json(thread.clone()).unwrap(),
        message: TurnMessage {
            created_by: conn_contract::OrchestrationV2Actor::User,
            creation_source: conn_contract::OrchestrationV2CreationSource::Web,
            scheduled_task_id: None,
            sender_thread_id: None,
            injected: Default::default(),
            message_id: format!("message-{attempt}").as_str().into(),
            text: text.into(),
            attachments: vec![],
        },
        model_selection: from_json(
            json!({"instanceId": "claudeAgent", "model": "claude-sonnet-4-6"}),
        )
        .unwrap(),
        runtime_policy: from_json(
            json!({"runtimeMode": runtime_mode, "interactionMode": "default", "cwd": "/workspace"}),
        )
        .unwrap(),
    }
}

fn replay(name: &str, runtime_mode: &str) -> Replay {
    let lines: Vec<Value> = testdata::cli(name)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let native = lines
        .iter()
        .find_map(|l| l["msg"]["session_id"].as_str().filter(|s| !s.is_empty()))
        .unwrap()
        .to_string();
    let mode = crate::launch::permission_mode_for(&crate::launch::PolicyInput {
        runtime_mode,
        interaction_mode: "default",
        ..Default::default()
    });
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let mut thread = provider_thread(&native);
    let mut replay = Replay {
        events: vec![],
        writes: vec![],
        skipped: vec![],
    };
    let mut turn = 0;
    for (i, line) in lines.iter().enumerate() {
        let msg = &line["msg"];
        let outs = match (
            line["dir"].as_str().unwrap(),
            msg["type"].as_str().unwrap_or(""),
        ) {
            ("out", "user") if msg["priority"] == "now" => {
                mapper.steer_sent(msg["uuid"].as_str().unwrap(), "message-steer-1")
            }
            ("out", "user") => {
                turn += 1;
                let content = &msg["message"]["content"];
                let text = content.as_str().unwrap_or_else(|| {
                    content
                        .as_array()
                        .unwrap()
                        .iter()
                        .find_map(|b| b["text"].as_str())
                        .unwrap()
                });
                let mut input = turn_input(turn, &thread, text, runtime_mode);
                input.context_window = Some(200_000);
                mapper.begin_turn(&input, mode)
            }
            ("out", "control_request") if msg["request"]["subtype"] == "interrupt" => {
                mapper.mark_interrupted();
                vec![]
            }
            ("end", _) => mapper.end_process_subagents(0, false),
            ("in", "control_response") | ("out", _) => vec![],
            ("in", _) => {
                let mut outs = mapper.handle(Inbound::from_value(msg.clone()));
                // Answer each permission prompt as the recording did.
                let pending: Vec<String> = outs
                    .iter()
                    .filter_map(|o| match o {
                        Out::Event(ProviderEvent::RuntimeRequestUpdated {
                            runtime_request,
                            ..
                        }) => {
                            let r = to_json(runtime_request);
                            (r["status"] == "pending")
                                .then(|| r["id"].as_str().unwrap().to_string())
                        }
                        _ => None,
                    })
                    .collect();
                for request_id in pending {
                    let answer = lines[i..]
                        .iter()
                        .find(|l| l["dir"] == "out" && l["msg"]["type"] == "control_response")
                        .unwrap();
                    let allow = answer["msg"]["response"]["response"]["behavior"] == "allow";
                    let decision = if allow { "accept" } else { "decline" };
                    outs.extend(
                        mapper
                            .respond(&RuntimeRequestResponse {
                                request_id: request_id.as_str().into(),
                                decision: Some(from_json(json!(decision)).unwrap()),
                                feedback: None,
                                answers: None,
                            })
                            .unwrap(),
                    );
                }
                outs
            }
            _ => vec![],
        };
        // The engine answers a continuation request by starting the next turn.
        let mut outs = outs;
        if outs
            .iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::ContinuationRequested(_))))
        {
            turn += 1;
            let mut input = turn_input(turn, &thread, "", runtime_mode);
            input.context_window = Some(200_000);
            let next = mapper.begin_continuation(&input, mode);
            outs.extend(next);
        }
        for out in outs {
            match out {
                Out::Event(event) => {
                    let value = serde_json::to_value(&event).unwrap();
                    if value["type"] == "provider_thread.updated" {
                        thread = value["providerThread"].clone();
                    }
                    replay.events.push(value);
                }
                Out::Write(line) => replay.writes.push(serde_json::from_str(&line).unwrap()),
                Out::Skipped(kind) => replay.skipped.push(kind),
                Out::TailOutput { .. }
                | Out::StopTail { .. }
                | Out::StopTask { .. }
                | Out::ReadMemberTranscript(_) => {}
            }
        }
    }
    replay
}

/// Makes both sides comparable. Each rule is a known, accepted difference (see README):
/// - runtime request and plan ids end in a random uuid: renamed `REQ<n>` in order.
/// - `threadId: null` (Rust `Option`) vs an absent key (TS) on `provider_turn.updated`.
/// - TS-only fields: `nativeMetadata` (attachment budget), `goal`, `pendingBackgroundWork`,
///   `failureItemOrdinal`.
/// - TS emits `provider_turn.updated` again with unchanged usage after `message_delta`; equal
///   consecutive usage updates are folded.
/// - TS re-sends an unchanged provider thread when Claude's background-task roster changes
///   (`pendingBackgroundTasks`, which the trait does not carry): the field is dropped and a
///   thread equal to the last one sent is folded.
/// - A running turn's partial `turnTokenUsage` is Conn's own: TS sends it only when the turn ends.
fn normalize(events: &[Value]) -> Vec<Value> {
    let mut text = serde_json::to_string(events).unwrap();
    let mut ids: Vec<String> = Vec::new();
    for event in events {
        if let Some(id) = event["runtimeRequest"]["id"].as_str()
            && !ids.iter().any(|x| x == id)
        {
            ids.push(id.to_string());
        }
    }
    for (n, id) in ids.iter().enumerate() {
        let alias = format!("REQ{}", n + 1);
        text = text.replace(&ids::encode_component(&ids::encode_component(id)), &alias);
        text = text.replace(&ids::encode_component(id), &alias);
        text = text.replace(id, &alias);
    }
    let mut out: Vec<Value> = Vec::new();
    for mut event in serde_json::from_str::<Vec<Value>>(&text).unwrap() {
        if matches!(
            event["type"].as_str(),
            Some("continuation.requested" | "continuation.updated")
        ) {
            continue;
        }
        let obj = event.as_object_mut().unwrap();
        obj.remove("driver");
        obj.remove("pendingBackgroundWork");
        obj.remove("failureItemOrdinal");
        if obj.get("threadId") == Some(&Value::Null) {
            obj.remove("threadId");
        }
        if let Some(thread) = obj.get_mut("providerThread").and_then(Value::as_object_mut) {
            thread.remove("nativeMetadata");
            thread.remove("goal");
            thread.remove("pendingBackgroundTasks");
        }
        if event["providerTurn"]["status"] == "running" {
            let turn = event["providerTurn"].as_object_mut().unwrap();
            turn.remove("turnTokenUsage");
        }
        if event["type"] == "provider_turn.updated" && out.last() == Some(&event) {
            continue;
        }
        if event["type"] == "provider_thread.updated"
            && out.iter().rfind(|e| e["type"] == "provider_thread.updated") == Some(&event)
        {
            continue;
        }
        out.push(event);
    }
    out
}

fn ts_events(name: &str) -> Vec<Value> {
    let file: Value = serde_json::from_str(testdata::ts_events(name)).unwrap();
    file["events"].as_array().unwrap().clone()
}

fn assert_same(name: &str, runtime_mode: &str) -> Replay {
    let replay = replay(name, runtime_mode);
    let ours = normalize(&replay.events);
    let theirs = normalize(&ts_events(name));
    for (i, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        assert_eq!(
            a,
            b,
            "{name}: event {i} differs\nrust: {}\nts:   {}",
            serde_json::to_string(a).unwrap(),
            serde_json::to_string(b).unwrap()
        );
    }
    assert_eq!(
        ours.len(),
        theirs.len(),
        "{name}: event count; rust types {:?}",
        ours.iter().map(|e| e["type"].clone()).collect::<Vec<_>>()
    );
    replay
}

#[test]
fn simple_turn_matches_the_ts_adapter() {
    let replay = assert_same("e01_turn", "full-access");
    let last = replay.events.last().unwrap();
    assert_eq!(last["type"], "turn.terminal");
    assert_eq!(last["status"], "completed");
    assert!(replay.writes.is_empty());
}

#[test]
fn permission_turn_matches_the_ts_adapter_and_answers_like_the_sdk() {
    let replay = assert_same("e06_permissions", "approval-required");
    let behaviors: Vec<_> = replay
        .writes
        .iter()
        .map(|w| w["response"]["response"]["behavior"].clone())
        .collect();
    assert_eq!(behaviors, [json!("deny"), json!("allow")]);
    let deny = &replay.writes[0]["response"];
    assert_eq!(deny["request_id"], "1e332ec6-7928-4b84-9d9a-45df17032778");
    assert_eq!(deny["response"]["message"], "User declined tool execution.");
    assert_eq!(
        deny["response"]["toolUseID"],
        "toolu_013vpcpsPLYmZnii5PpFCJBd"
    );
    let allow = &replay.writes[1]["response"]["response"];
    assert_eq!(allow["updatedInput"]["command"], "touch allowed.txt");
}

#[test]
fn interrupted_turn_then_next_turn_match_the_ts_adapter() {
    let replay = assert_same("e03_interrupt", "full-access");
    let statuses: Vec<_> = replay
        .events
        .iter()
        .filter(|e| e["type"] == "turn.terminal")
        .map(|e| e["status"].clone())
        .collect();
    assert_eq!(statuses, [json!("interrupted"), json!("completed")]);
}

#[test]
fn background_subagent_and_its_continuation_match_the_ts_adapter() {
    assert_same("e12_subagent", "full-access");
}

#[test]
fn foreground_subagent_matches_the_ts_adapter() {
    assert_same("e13_subagent_fg", "full-access");
}

#[test]
fn steer_matches_the_ts_adapter() {
    let replay = assert_same("e14_steer", "full-access");
    let steers: Vec<_> = replay
        .events
        .iter()
        .filter(|e| e["type"] == "steer.updated")
        .map(|e| e["status"].clone())
        .collect();
    assert_eq!(steers, [json!("pending"), json!("completed")]);
}

#[test]
fn image_turn_matches_the_ts_adapter() {
    assert_same("e15_image", "full-access");
}

#[test]
fn second_turn_matches_the_ts_adapter() {
    assert_same("e02_second_turn", "full-access");
}

#[test]
fn a_killed_cli_fails_the_turn_with_a_transport_error() {
    let lines: Vec<Value> = testdata::cli("e10_kill")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let native = lines
        .iter()
        .find_map(|l| l["msg"]["session_id"].as_str().filter(|s| !s.is_empty()))
        .unwrap();
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let mut events = Vec::new();
    for line in &lines {
        let outs = match (line["dir"].as_str().unwrap(), line["msg"]["type"].as_str()) {
            ("out", Some("user")) => mapper.begin_turn(
                &turn_input(1, &provider_thread(native), "x", "full-access"),
                "bypassPermissions",
            ),
            ("in", Some(_)) => mapper.handle(Inbound::from_value(line["msg"].clone())),
            _ => vec![],
        };
        events.extend(outs);
    }
    // The recording ends at SIGKILL: stdout closed with no `result`.
    assert!(mapper.turn_active());
    events.extend(mapper.on_exit(false, "The Claude process exited unexpectedly (signal 9)."));
    let Some(Out::Event(ProviderEvent::TurnTerminal(terminal))) = events.last() else {
        panic!("expected a terminal")
    };
    let failure = to_json(terminal.failure.as_ref().unwrap());
    assert_eq!(failure["class"], "transport_error");
    assert_eq!(failure["code"], "claude_process_exited");
    assert!(!mapper.turn_active());
}

#[test]
fn every_recording_replays_without_skips_or_panics() {
    for (name, _) in testdata::cli_transcripts() {
        let replay = replay(name, "full-access");
        // An unknown --resume id: the CLI answers with one `result` before any turn exists,
        // which is never a wake (upstream #48683).
        let expected: &[&str] = if name == "e09_resume_missing" {
            &["result (conversation not found)"]
        } else {
            &[]
        };
        assert_eq!(replay.skipped, expected, "{name}");
    }
}

fn question_round_trip(request: Value, answers: Value) -> (Value, Value) {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("n1"), "ask", "full-access"),
        "bypassPermissions",
    );
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "control_request", "request_id": "cli-1", "request": request,
    })));
    let request = outs
        .iter()
        .find_map(|o| match o {
            Out::Event(ProviderEvent::RuntimeRequestUpdated {
                runtime_request, ..
            }) => Some(to_json(runtime_request)),
            _ => None,
        })
        .unwrap();
    assert_eq!(request["kind"], "user_input");
    let item = outs
        .iter()
        .find_map(|o| match o {
            Out::Event(ProviderEvent::TurnItemUpdated { turn_item }) => Some(to_json(turn_item)),
            _ => None,
        })
        .unwrap();
    assert_eq!(item["type"], "user_input_request");
    let reply = mapper
        .respond(&RuntimeRequestResponse {
            request_id: request["id"].as_str().unwrap().into(),
            decision: None,
            feedback: None,
            answers: Some(from_json(answers).unwrap()),
        })
        .unwrap();
    let Out::Write(line) = &reply[0] else {
        panic!()
    };
    let reply: Value = serde_json::from_str(line).unwrap();
    assert_eq!(reply["response"]["request_id"], "cli-1");
    (
        item["questions"].clone(),
        reply["response"]["response"].clone(),
    )
}

fn ask_user_question(questions: Value, answers: Value) -> (Value, Value) {
    let (shown, reply) = question_round_trip(
        json!({"subtype": "can_use_tool", "tool_name": "AskUserQuestion",
               "input": {"questions": questions}, "tool_use_id": "toolu_q"}),
        answers,
    );
    assert_eq!(reply["behavior"], "allow");
    assert_eq!(reply["updatedInput"]["questions"], questions);
    (shown, reply["updatedInput"]["answers"].clone())
}

#[test]
fn ask_user_question_round_trip() {
    let (shown, answers) = ask_user_question(
        json!([{"question": "Pick one", "header": "Choice",
            "options": [{"label": "A", "description": "first"}, {"label": "B"}], "multiSelect": true}]),
        json!({"q0": ["A", "B"]}),
    );
    assert_eq!(shown[0]["id"], "q0");
    assert_eq!(shown[0]["question"], "Pick one");
    assert_eq!(shown[0]["options"][1]["description"], "B");
    assert_eq!(answers, json!({"Pick one": "A, B"}));
}

#[test]
fn ask_user_question_numbers_only_emitted_questions_and_preserves_sdk_keys() {
    let long = "Which option should we use? It's a choice: keep, replace, or defer. ".repeat(9);
    assert!(long.len() > 500);
    let (shown, answers) = ask_user_question(
        json!([{"question": "  "}, {"question": "First?"}, {}, {"question": long},
               {"question": "  Last?  "}]),
        json!({"q0": "start", "q1": ["keep", "defer"], "q2": "end"}),
    );
    assert_eq!(shown.as_array().unwrap().len(), 3);
    assert_eq!(shown[0]["id"], "q0");
    assert_eq!(shown[0]["question"], "First?");
    assert_eq!(shown[1]["id"], "q1");
    assert_eq!(shown[1]["question"], long.trim());
    assert_eq!(shown[2]["id"], "q2");
    assert_eq!(shown[2]["question"], "Last?");
    assert_eq!(
        answers,
        json!({"First?": "start", (long): "keep, defer", "  Last?  ": "end"})
    );
}

#[test]
fn ask_user_question_accepts_text_keys_and_prefers_short_ids() {
    let (_, answers) = ask_user_question(
        json!([{"question": "First?"}, {"question": " Second? "}, {"question": "Third?"}]),
        json!({"First?": ["A", "B"], "Second?": "C", "Third?": "old", "q2": "new"}),
    );
    assert_eq!(
        answers,
        json!({"First?": "A, B", " Second? ": "C", "Third?": "new"})
    );
}

#[test]
fn ask_user_question_does_not_reuse_a_short_id_as_another_answer() {
    let (_, answers) = ask_user_question(
        json!([{"question": "First?"}, {"question": "q0"}]),
        json!({"q0": "only the first"}),
    );
    assert_eq!(answers, json!({"First?": "only the first"}));
}

#[test]
fn resume_dialog_accepts_short_and_legacy_keys() {
    let question = "This session has been idle for 90 minutes and holds about 250000 tokens. Compact it before resuming?";
    for (answers, result) in [
        (json!({"resume": ["Compact and resume"]}), "compact"),
        (json!({(question): "Don't ask again"}), "never"),
        (
            json!({"resume": "Keep full history", (question): "Compact and resume"}),
            "continue",
        ),
    ] {
        let (shown, reply) = question_round_trip(
            json!({"subtype": "request_user_dialog", "dialog_kind": "resume_return",
                   "payload": {"sessionAgeMinutes": 90, "estimatedTokens": 250000}}),
            answers,
        );
        assert_eq!(shown[0]["id"], "resume");
        assert_eq!(shown[0]["question"], question);
        assert_eq!(reply, json!({"behavior": "completed", "result": result}));
    }
}

#[test]
fn plan_dialog_and_withdrawn_requests() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("n1"), "plan", "approval-required"),
        "default",
    );
    // ExitPlanMode: the plan is captured and the tool denied, as upstream does.
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "control_request", "request_id": "cli-plan",
        "request": {"subtype": "can_use_tool", "tool_name": "ExitPlanMode",
                    "input": {"plan": "1. Do it"}, "tool_use_id": "toolu_plan"},
    })));
    let plan = outs.iter().find_map(|o| match o {
        Out::Event(ProviderEvent::PlanUpdated { plan }) => Some(to_json(plan)),
        _ => None,
    });
    assert_eq!(plan.unwrap()["markdown"], "1. Do it");
    let Some(Out::Write(deny)) = outs.last() else {
        panic!()
    };
    assert!(deny.contains("\"behavior\":\"deny\""));

    // A permission prompt the CLI withdraws is cancelled and still answered.
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "control_request", "request_id": "cli-2",
        "request": {"subtype": "can_use_tool", "tool_name": "Write",
                    "input": {"file_path": "/x"}, "tool_use_id": "toolu_w"},
    })));
    assert!(
        outs.iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::RuntimeRequestUpdated { .. })))
    );
    let outs = mapper.handle(Inbound::from_value(
        json!({"type": "control_cancel_request", "request_id": "cli-2"}),
    ));
    let cancelled = outs.iter().find_map(|o| match o {
        Out::Event(ProviderEvent::RuntimeRequestUpdated {
            runtime_request, ..
        }) => Some(to_json(runtime_request)),
        _ => None,
    });
    assert_eq!(cancelled.unwrap()["status"], "cancelled");
    assert!(matches!(outs.last(), Some(Out::Write(w)) if w.contains("\"interrupt\":true")));

    // Required fields the approval card cannot answer are cancelled.
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "control_request", "request_id": "cli-3",
        "request": {"subtype": "elicitation", "mcp_server_name": "s", "message": "token?",
                    "requested_schema": {"type": "object", "required": ["t"], "properties": {"t": {"type": "string"}}}},
    })));
    assert!(matches!(&outs[..], [Out::Write(w)] if w.contains("cancel")));
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "control_request", "request_id": "cli-4",
        "request": {"subtype": "request_user_dialog", "dialog_kind": "other_kind", "payload": {}},
    })));
    assert!(matches!(&outs[..], [Out::Write(w)] if w.contains("cancelled")));
    // A field-less elicitation becomes an approval card; Approve accepts it.
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "control_request", "request_id": "cli-5",
        "request": {"subtype": "elicitation", "mcp_server_name": "s", "message": "Continue?",
                    "requested_schema": {"type": "object", "properties": {}}},
    })));
    let id = outs
        .iter()
        .find_map(|o| match o {
            Out::Event(ProviderEvent::RuntimeRequestUpdated {
                runtime_request, ..
            }) => to_json(runtime_request)["id"].as_str().map(str::to_string),
            _ => None,
        })
        .unwrap();
    let reply = mapper
        .respond(&RuntimeRequestResponse {
            request_id: id.as_str().into(),
            decision: Some(from_json(json!("accept")).unwrap()),
            feedback: None,
            answers: None,
        })
        .unwrap();
    assert!(matches!(&reply[..], [Out::Write(w)] if w.contains("\"action\":\"accept\"")));
}

/// A child thread launched for `sonnet`, by the `Agent` input or by the child's own assistant
/// frame, records the release Claude Code reported for it (`canonicalClaudeSubagentModel`).
#[test]
fn subagent_models_resolve_through_the_turns_catalog() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.set_catalog(vec![
        json!({"slug": "claude-sonnet-9", "aliases": ["sonnet"]}),
    ]);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("n1"), "x", "full-access"),
        "bypassPermissions",
    );
    let frames = [
        json!({"type": "assistant", "uuid": "r1", "message": {"id": "m_root",
            "model": "claude-sonnet-4-6", "content": [{"type": "tool_use", "id": "toolu_a",
            "name": "Agent", "input": {"description": "a", "prompt": "a", "model": "sonnet"}}]}}),
        json!({"type": "system", "subtype": "task_started", "task_id": "t1",
            "tool_use_id": "toolu_a", "description": "a"}),
        json!({"type": "assistant", "parent_tool_use_id": "toolu_b", "uuid": "u2",
            "message": {"id": "m_b", "model": "sonnet", "content": [{"type": "text", "text": "b"}]}}),
        json!({"type": "system", "subtype": "task_started", "task_id": "t2",
            "tool_use_id": "toolu_b", "description": "b"}),
    ];
    let mut models = Vec::new();
    for frame in frames {
        for out in mapper.handle(Inbound::from_value(frame)) {
            if let Out::Event(event) = out {
                let event = serde_json::to_value(&event).unwrap();
                if event["type"] == "app_thread.created" {
                    models.push(event["appThread"]["modelSelection"]["model"].clone());
                }
            }
        }
    }
    assert_eq!(models, [json!("claude-sonnet-9"), json!("claude-sonnet-9")]);
}

#[test]
fn subagent_compaction_and_retry_frames_decode_without_failing() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("n1"), "x", "full-access"),
        "bypassPermissions",
    );
    let frames = [
        json!({"type": "stream_event", "parent_tool_use_id": "toolu_agent",
               "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "sub"}}}),
        json!({"type": "assistant", "parent_tool_use_id": "toolu_agent", "uuid": "u1",
               "message": {"id": "m_sub", "model": "claude-haiku-5-5", "content": [{"type": "text", "text": "sub"}]}}),
        json!({"type": "system", "subtype": "task_started", "task_id": "t1", "tool_use_id": "toolu_agent"}),
        json!({"type": "system", "subtype": "status", "status": "compacting"}),
        json!({"type": "system", "subtype": "compact_boundary", "uuid": "c1",
               "compact_metadata": {"trigger": "auto", "pre_tokens": 190000, "post_tokens": 20000}}),
        json!({"type": "system", "subtype": "api_retry", "attempt": 1, "max_retries": 10,
               "retry_delay_ms": 500, "error_status": 529, "error": "overloaded"}),
        json!({"type": "brand_new_kind"}),
    ];
    let mut kinds = Vec::new();
    for frame in frames {
        for out in mapper.handle(Inbound::from_value(frame)) {
            match out {
                Out::Event(event) => {
                    kinds.push(serde_json::to_value(&event).unwrap()["type"].clone())
                }
                Out::Skipped(kind) => kinds.push(json!(format!("skip:{kind}"))),
                Out::Write(_)
                | Out::TailOutput { .. }
                | Out::StopTail { .. }
                | Out::StopTask { .. }
                | Out::ReadMemberTranscript(_) => {}
            }
        }
    }
    assert_eq!(
        kinds,
        [
            // task_started opens the row and replays the child reply it held.
            "app_thread.created",
            "node.updated",
            "subagent.updated",
            "node.updated",
            "message.updated",
            "turn_item.updated",
            "turn_item.updated",
            "message.updated",
            "turn_item.updated",
            // compacting, then the boundary with its token count.
            "turn_item.updated",
            "provider_turn.updated",
            "turn_item.updated",
            // api_retry row.
            "turn_item.updated",
            "skip:brand_new_kind",
        ]
        .map(|k| json!(k))
    );
    assert!(mapper.turn_active());
}

/// Per-session state must not grow with the number of turns: replays the subagent, steer and
/// continuation recordings 200 times into one mapper.
#[test]
fn mapper_state_stays_bounded_over_many_turns() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let mut sizes = Vec::new();
    for round in 0..200 {
        for name in ["e12_subagent", "e14_steer", "e06_permissions"] {
            let thread = provider_thread("n-bounded");
            for line in testdata::cli(name).lines() {
                let line: Value = serde_json::from_str(line).unwrap();
                let msg = &line["msg"];
                match (line["dir"].as_str(), msg["type"].as_str()) {
                    (Some("out"), Some("user")) if msg["priority"] == "now" => {
                        mapper.steer_sent(msg["uuid"].as_str().unwrap(), "m");
                    }
                    (Some("out"), Some("user")) => {
                        if mapper.turn_active() {
                            mapper.on_exit(true, "next round");
                        }
                        mapper.begin_turn(&turn_input(1, &thread, "x", "full-access"), "default");
                    }
                    (Some("in"), Some(_)) => {
                        let outs = mapper.handle(Inbound::from_value(msg.clone()));
                        if outs.iter().any(|o| {
                            matches!(o, Out::Event(ProviderEvent::ContinuationRequested(_)))
                        }) {
                            mapper.begin_continuation(
                                &turn_input(2, &thread, "", "full-access"),
                                "default",
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        if mapper.turn_active() {
            mapper.on_exit(true, "end of round");
        }
        if round == 1 || round == 199 {
            sizes.push(mapper.held_sizes());
        }
    }
    assert_eq!(sizes[0], sizes[1], "state after round 2 vs round 200");
}

#[test]
fn plan_mode_without_approvals_denies_tools() {
    // `interactionMode: plan` with `approvalPolicy: never`: upstream's callback denies the tool
    // without a prompt (ClaudeAdapterV2 canUseTool).
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("n1"), "plan", "approval-required"),
        "plan",
    );
    mapper.set_policy_asks(true);
    mapper.set_plan_without_approvals(true);
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "control_request", "request_id": "cli-w",
        "request": {"subtype": "can_use_tool", "tool_name": "Write",
                    "input": {"file_path": "/x"}, "tool_use_id": "toolu_w"},
    })));
    assert!(
        !outs
            .iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::RuntimeRequestUpdated { .. })))
    );
    let Some(Out::Write(deny)) = outs.last() else {
        panic!("a reply expected: {outs:?}")
    };
    assert!(deny.contains("approvals are disabled for this thread"));
}

/// The background roster keeps its bounds when Claude starts many tasks and never reports
/// them done: at most 64 tasks and 64 task-to-call links.
#[test]
fn the_background_roster_stays_bounded() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("n-roster"), "x", "full-access"),
        "default",
    );
    for n in 0..1_000 {
        let started = json!({
            "type": "system", "subtype": "task_started", "session_id": "s",
            "task_id": format!("task-{n}"), "tool_use_id": format!("toolu-{n}"),
            "task_type": "local_bash", "description": "sleep", "is_backgrounded": true,
        });
        mapper.handle(Inbound::from_value(started));
        let monitor = json!({
            "type": "assistant", "parent_tool_use_id": null, "uuid": format!("u-{n}"),
            "message": {"id": format!("m-{n}"), "content": [
                {"type": "tool_use", "id": format!("mon-{n}"), "name": "Monitor", "input": {}}
            ]},
        });
        mapper.handle(Inbound::from_value(monitor));
    }
    let [.., roster] = mapper.held_sizes();
    // Tasks, links, open Monitor calls, Monitor tasks, known tasks, wake-eligible ids, owed ids.
    assert!(roster <= 64 * 7, "roster state: {roster}");
    let outs = mapper.on_exit(false, "done");
    let cleared = outs.iter().rev().find_map(|o| match o {
        Out::Event(ProviderEvent::ProviderThreadUpdated { provider_thread }) => {
            Some(serde_json::to_value(provider_thread).unwrap()["pendingBackgroundTasks"].clone())
        }
        _ => None,
    });
    assert_eq!(cleared, Some(json!([])), "a failed turn clears the roster");
}

fn last_roster(outs: &[Out]) -> Option<serde_json::Value> {
    outs.iter().rev().find_map(|o| match o {
        Out::Event(ProviderEvent::ProviderThreadUpdated { provider_thread }) => {
            Some(serde_json::to_value(provider_thread).ok()?["pendingBackgroundTasks"].clone())
        }
        _ => None,
    })
}

/// `awaitBackgroundTasks`: only roster tasks match; they are published with `awaited`.
#[test]
fn awaited_background_tasks_are_marked() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("n-await");
    mapper.begin_turn(&turn_input(1, &thread, "x", "full-access"), "default");
    mapper.handle(Inbound::from_value(json!({
        "type": "system", "subtype": "task_started", "session_id": "s", "task_id": "bg1",
        "tool_use_id": "toolu-bg1", "task_type": "local_bash", "description": "sleep",
        "is_backgrounded": true,
    })));
    let thread_json = serde_json::to_value(&thread).unwrap();
    let (matched, outs) =
        mapper.await_background_tasks(&thread_json, &["bg1".into(), "nope".into()], true);
    assert_eq!(matched, vec!["bg1".to_string()]);
    assert_eq!(
        last_roster(&outs),
        Some(
            json!([{"taskId": "bg1", "kind": "command", "description": "sleep",
                     "nativeItemId": "toolu-bg1", "awaited": true}])
        )
    );
    let (matched, outs) = mapper.await_background_tasks(&thread_json, &["bg1".into()], false);
    assert_eq!(matched, vec!["bg1".to_string()]);
    assert_eq!(last_roster(&outs).unwrap()[0].get("awaited"), None);
    let (matched, outs) = mapper.await_background_tasks(&thread_json, &["nope".into()], true);
    assert!(matched.is_empty() && outs.is_empty());
}

/// `trackClaudeScheduledWakeup`: a ScheduleWakeup result puts upstream's stable entry on the
/// roster; a later `stop` (scheduledFor 0) takes it off.
#[test]
fn a_scheduled_wakeup_is_listed_until_cancelled() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("n-wake");
    mapper.begin_turn(&turn_input(1, &thread, "x", "full-access"), "default");
    let call = |id: &str| {
        Inbound::from_value(json!({
            "type": "assistant", "parent_tool_use_id": null, "uuid": format!("u-{id}"),
            "message": {"id": format!("m-{id}"), "content": [
                {"type": "tool_use", "id": id, "name": "ScheduleWakeup", "input": {}}
            ]},
        }))
    };
    let result = |id: &str, due: u64| {
        Inbound::from_value(json!({
            "type": "user", "parent_tool_use_id": null,
            "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]},
            "tool_use_result": {"scheduledFor": due},
        }))
    };
    mapper.handle(call("w1"));
    mapper.handle(result("w1", 4_000_000_000_000));
    assert!(mapper.has_pending_background_work());
    let thread_json = serde_json::to_value(&thread).unwrap();
    let (_, outs) = mapper.await_background_tasks(&thread_json, &[], true);
    assert!(outs.is_empty());
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "system", "subtype": "background_tasks_changed", "tasks": [],
    })));
    assert_eq!(
        last_roster(&outs),
        Some(
            json!([{"taskId": "claude-scheduled-wakeup", "kind": "background_task",
                     "description": "Scheduled wakeup"}])
        )
    );
    mapper.handle(call("w2"));
    mapper.handle(result("w2", 0));
    let outs = mapper.handle(Inbound::from_value(json!({
        "type": "system", "subtype": "background_tasks_changed", "tasks": [],
    })));
    assert_eq!(last_roster(&outs), Some(json!([])));
    assert!(!mapper.has_pending_background_work());
}

#[test]
fn workflow_run_matches_the_ts_adapter() {
    let replay = assert_same("e16_workflow", "full-access");
    assert!(
        replay
            .events
            .iter()
            .any(|e| e["subagent"]["workflow"]["name"] == "Audit")
    );
}

#[test]
fn workflow_progress_after_the_root_turn_matches_the_ts_adapter() {
    assert_same("e17_workflow_idle", "full-access");
    let frames: Vec<Value> = testdata::cli("e17_workflow_idle")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["msg"].clone())
        .collect();
    let frame = |subtype: &str| {
        frames
            .iter()
            .find(|msg| msg["subtype"] == subtype)
            .unwrap()
            .clone()
    };
    let result = frames
        .iter()
        .find(|msg| msg["type"] == "result")
        .unwrap()
        .clone();
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("workflow-session");
    mapper.begin_turn(
        &turn_input(1, &thread, "workflow", "full-access"),
        "default",
    );
    mapper.handle(Inbound::from_value(frame("task_started")));
    mapper.handle(Inbound::from_value(result.clone()));
    mapper.begin_turn(
        &turn_input(2, &thread, "another turn", "full-access"),
        "default",
    );
    mapper.handle(Inbound::from_value(result));
    let updates = mapper.handle(Inbound::from_value(frame("task_progress")));
    assert!(updates.iter().any(
        |out| matches!(out, Out::Event(ProviderEvent::SubagentUpdated { subagent })
        if to_json(subagent)["workflow"]["agents"][0]["label"] == "Reviewer")
    ));
    assert!(
        updates
            .iter()
            .any(|out| matches!(out, Out::Event(ProviderEvent::AppThreadCreated { .. })))
    );
    assert!(!updates.iter().any(
        |out| matches!(out, Out::Event(ProviderEvent::TurnItemUpdated { turn_item })
        if to_json(turn_item)["threadId"] == THREAD)
    ));
}

#[test]
fn workflow_process_exit_matches_the_ts_adapter() {
    assert_same("e18_workflow_exit", "full-access");
}

#[test]
fn a_retired_process_cannot_stop_or_settle_a_replacements_workflow() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("workflow-processes");
    mapper.begin_turn(&turn_input(1, &thread, "x", "full-access"), "default");
    let started = |task: &str| {
        Inbound::from_value(json!({
            "type":"system", "subtype":"task_started", "task_id":task, "tool_use_id":task,
            "task_type":"local_workflow", "workflow_name":"Review"
        }))
    };
    mapper.handle(started("old"));
    mapper.new_process(1);
    let thread = serde_json::to_value(thread).unwrap();
    assert!(!mapper.workflow_stop(&thread, "old", true));
    mapper.handle(started("new"));
    let ended = mapper.end_process_subagents(0, false);
    let events: Vec<Value> = ended
        .into_iter()
        .filter_map(|out| match out {
            Out::Event(event) => Some(serde_json::to_value(event).unwrap()),
            _ => None,
        })
        .collect();
    assert!(
        events
            .iter()
            .any(|e| e["subagent"]["nativeTaskRef"]["nativeId"] == "old"
                && e["subagent"]["status"] == "failed")
    );
    assert!(
        !events
            .iter()
            .any(|e| e["subagent"]["nativeTaskRef"]["nativeId"] == "new")
    );
    assert!(mapper.workflow_stop(&thread, "new", true));
    assert!(mapper.turn_active());
}

/// `ClaudeAdapterV2.test.ts` "stops the run's live workflow after root result api_error,
/// continuation=true, pending Stop=…": Claude reports the live workflow's `task_started`
/// again for a wake; the continuation then owns it, so its failed root stops it. Both frame
/// orders: the restart while the root is idle (upstream's case), and inside the open continuation.
#[test]
fn a_failed_continuation_stops_the_workflow_it_took_over() {
    let started = json!({"type":"system", "subtype":"task_started", "task_id":"wf1",
        "tool_use_id":"run1", "task_type":"local_workflow", "workflow_name":"Review",
        "description":"Review", "prompt":"workflow()"});
    let result = |is_error: bool, text: &str| {
        json!({"type":"result", "subtype":"success", "is_error":is_error,
            "terminal_reason": if is_error { "api_error" } else { "completed" },
            "result":text, "duration_ms":1, "duration_api_ms":1, "num_turns":1, "usage":{},
            "modelUsage":{}, "total_cost_usd":0})
    };
    let wake_start = json!({"type":"assistant", "parent_tool_use_id":null, "uuid":"wake-1",
        "message":{"id":"m-wake", "content":[{"type":"text","text":"Checking the workflow."}]}});
    for (restart_inside, pending_stop) in [(false, false), (false, true), (true, false)] {
        let case = format!("restart_inside={restart_inside} pending_stop={pending_stop}");
        let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
        let thread = provider_thread("continuation-workflow");
        mapper.begin_turn(
            &turn_input(1, &thread, "workflow", "full-access"),
            "default",
        );
        mapper.handle(Inbound::from_value(started.clone()));
        mapper.handle(Inbound::from_value(result(false, "Launched.")));
        assert!(mapper.has_pending_background_work(), "{case}");
        let thread_json = serde_json::to_value(&thread).unwrap();
        if pending_stop {
            assert!(mapper.workflow_stop(&thread_json, "wf1", true), "{case}");
        }
        let mut frames = vec![started.clone(), result(true, "Root turn ended.")];
        if restart_inside {
            frames.insert(0, wake_start.clone());
        }
        let mut outs = Vec::new();
        for frame in frames {
            let step = mapper.handle(Inbound::from_value(frame));
            let wake = step
                .iter()
                .any(|o| matches!(o, Out::Event(ProviderEvent::ContinuationRequested(_))));
            outs.extend(step);
            if wake {
                outs.extend(
                    mapper
                        .begin_continuation(&turn_input(2, &thread, "", "full-access"), "default"),
                );
            }
        }
        let stops: Vec<&str> = outs
            .iter()
            .filter_map(|o| match o {
                Out::StopTask { task_id } => Some(task_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(stops, ["wf1"], "{case}");
        let events: Vec<Value> = outs
            .iter()
            .filter_map(|o| match o {
                Out::Event(event) => Some(serde_json::to_value(event).unwrap()),
                _ => None,
            })
            .collect();
        let turn = events
            .iter()
            .rev()
            .find(|e| e["type"] == "provider_turn.updated")
            .unwrap();
        assert_eq!(turn["providerTurn"]["status"], "failed", "{case}");
        assert_eq!(turn["providerTurn"]["runAttemptId"], "attempt-2", "{case}");
        let workflow = events
            .iter()
            .rev()
            .find(|e| e["subagent"]["nativeTaskRef"]["nativeId"] == "wf1")
            .unwrap();
        assert_eq!(workflow["subagent"]["status"], "failed", "{case}");
        assert_eq!(workflow["subagent"]["runId"], "run-attempt-2", "{case}");
        assert!(!mapper.has_pending_background_work(), "{case}");
        assert!(!mapper.workflow_stop(&thread_json, "wf1", true), "{case}");
    }
}

/// While the root is idle, Claude restarts a running workflow and then reports it done.
/// The continuation that the completion asks for must not replay the superseded start and
/// reopen the finished workflow.
#[test]
fn an_idle_restart_then_completion_leaves_the_workflow_finished() {
    let started = json!({"type":"system", "subtype":"task_started", "task_id":"wf1",
        "tool_use_id":"run1", "task_type":"local_workflow", "workflow_name":"Review",
        "description":"Review", "prompt":"workflow()"});
    let completed = json!({"type":"system", "subtype":"task_notification", "task_id":"wf1",
        "tool_use_id":"run1", "status":"completed", "summary":"Reviewed."});
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("idle-restart-workflow");
    mapper.begin_turn(
        &turn_input(1, &thread, "workflow", "full-access"),
        "default",
    );
    mapper.handle(Inbound::from_value(started.clone()));
    mapper.handle(Inbound::from_value(
        json!({"type":"result", "subtype":"success",
        "is_error":false, "result":"Launched.", "duration_ms":1, "duration_api_ms":1,
        "num_turns":1, "usage":{}, "modelUsage":{}, "total_cost_usd":0}),
    ));
    let mut outs = Vec::new();
    for frame in [started, completed] {
        let step = mapper.handle(Inbound::from_value(frame));
        let wake = step
            .iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::ContinuationRequested(_))));
        outs.extend(step);
        if wake {
            outs.extend(
                mapper.begin_continuation(&turn_input(2, &thread, "", "full-access"), "default"),
            );
        }
    }
    let last = outs
        .iter()
        .filter_map(|o| match o {
            Out::Event(event) => Some(serde_json::to_value(event).unwrap()),
            _ => None,
        })
        .rfind(|e| e["subagent"]["nativeTaskRef"]["nativeId"] == "wf1")
        .unwrap();
    assert_eq!(last["subagent"]["status"], "completed");
    assert!(!mapper.has_pending_background_work());
}

/// `readContainedWorkflowFile` refuses a path that is not absolute: a relative
/// `transcriptDir` is never read, and the progress excerpt stands in.
#[test]
fn a_relative_transcript_dir_is_not_read() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("workflow-relative");
    mapper.begin_turn(&turn_input(1, &thread, "x", "full-access"), "default");
    let frames = [
        json!({"type":"assistant", "parent_tool_use_id":null, "uuid":"wf-2", "message":{
            "id":"m-wf", "content":[{"type":"tool_use", "id":"tool-workflow", "name":"Run",
            "input":{"script":"await workflow.run()"}}]}}),
        json!({"type":"system", "subtype":"task_started", "task_id":"wf1",
            "tool_use_id":"tool-workflow", "task_type":"local_workflow", "workflow_name":"Audit",
            "description":"Audit code", "prompt":"await workflow.run()"}),
        json!({"type":"user", "parent_tool_use_id":null, "uuid":"wf-4", "message":{"role":"user",
            "content":[{"type":"tool_result", "tool_use_id":"tool-workflow", "content":"launched"}]},
            "tool_use_result":{"taskType":"local_workflow", "runId":"wf-run",
            "transcriptDir":"projects/workflow"}}),
        json!({"type":"system", "subtype":"task_progress", "task_id":"wf1",
            "tool_use_id":"tool-workflow", "description":"Review", "workflow_progress":[
            {"type":"workflow_agent", "index":0, "label":"Reviewer", "state":"done", "attempt":1,
             "startedAt":1, "lastProgressAt":5, "agentId":"a1", "resultPreview":"Looks good"}]}),
    ];
    let outs: Vec<Out> = frames
        .into_iter()
        .flat_map(|frame| mapper.handle(Inbound::from_value(frame)))
        .collect();
    assert!(
        !outs
            .iter()
            .any(|o| matches!(o, Out::ReadMemberTranscript(_)))
    );
    assert!(outs.iter().any(|o| matches!(o,
        Out::Event(ProviderEvent::TurnItemUpdated { turn_item })
            if to_json(turn_item)["text"] == "Partial answer from workflow progress:\n\nLooks good")));
}

/// A workflow with one member, `a1`, whose transcripts live in `dir`.
fn member_workflow(dir: &std::path::Path) -> (Mapper<FixedEnv>, Vec<Out>) {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("workflow-member");
    mapper.begin_turn(&turn_input(1, &thread, "x", "full-access"), "default");
    let frames = [
        json!({"type":"assistant", "parent_tool_use_id":null, "uuid":"wf-2", "message":{
            "id":"m-wf", "content":[{"type":"tool_use", "id":"tool-workflow", "name":"Run",
            "input":{"script":"await workflow.run()"}}]}}),
        json!({"type":"system", "subtype":"task_started", "task_id":"wf1",
            "tool_use_id":"tool-workflow", "task_type":"local_workflow", "workflow_name":"Audit",
            "description":"Audit code", "prompt":"await workflow.run()"}),
        json!({"type":"user", "parent_tool_use_id":null, "uuid":"wf-4", "message":{"role":"user",
            "content":[{"type":"tool_result", "tool_use_id":"tool-workflow", "content":"launched"}]},
            "tool_use_result":{"taskType":"local_workflow", "runId":"wf-run", "transcriptDir":dir}}),
    ];
    let outs = frames
        .into_iter()
        .flat_map(|frame| mapper.handle(Inbound::from_value(frame)))
        .collect();
    (mapper, outs)
}

fn member_progress(uuid: &str, result: Option<&str>) -> Inbound {
    let mut entry = json!({"type":"workflow_agent", "index":0, "label":"Reviewer",
        "state":"done", "attempt":1, "startedAt":0, "agentId":"a1"});
    if let Some(result) = result {
        entry["resultPreview"] = json!(result);
    }
    Inbound::from_value(
        json!({"type":"system", "subtype":"task_progress", "uuid":uuid,
        "task_id":"wf1", "tool_use_id":"tool-workflow", "description":"Review",
        "workflow_progress":[entry]}),
    )
}

fn coordinator_done() -> Inbound {
    Inbound::from_value(json!({"type":"system", "subtype":"task_notification",
        "task_id":"wf1", "tool_use_id":"tool-workflow", "status":"completed",
        "summary":"Audited."}))
}

fn transcript_line(uuid: &str, stop_reason: &str, text: &str) -> String {
    let line = json!({"type":"assistant", "uuid":uuid, "message":{"id":format!("m-{uuid}"),
        "role":"assistant", "stop_reason":stop_reason,
        "content":[{"type":"text","text":text}]}});
    format!("{line}\n")
}

fn append(file: &std::path::Path, text: &str) {
    use std::io::Write;
    let mut handle = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .unwrap();
    handle.write_all(text.as_bytes()).unwrap();
}

/// Runs the session's side of each transcript read the mapper asks for, as the session does.
/// `before_read` runs before the n-th read (0-based).
fn import_reads(
    mapper: &mut Mapper<FixedEnv>,
    outs: Vec<Out>,
    reads: &mut usize,
    before_read: &mut dyn FnMut(usize),
) -> Vec<Out> {
    let mut done = Vec::new();
    let mut queue: std::collections::VecDeque<Out> = outs.into();
    while let Some(out) = queue.pop_front() {
        let Out::ReadMemberTranscript(member) = out else {
            done.push(out);
            continue;
        };
        before_read(*reads);
        *reads += 1;
        let read = crate::session::read_member_transcript(&member, &member.dir);
        queue.extend(mapper.member_transcript(member, read));
    }
    done
}

/// The assistant texts of the member's child thread, by item id in the order first seen.
fn member_answers(outs: &[Out]) -> Vec<String> {
    let child = outs
        .iter()
        .find_map(|out| match out {
            Out::Event(event @ ProviderEvent::SubagentUpdated { .. }) => {
                let event = serde_json::to_value(event).unwrap();
                let member = event["subagent"]["nativeTaskRef"]["nativeId"]
                    .as_str()
                    .is_some_and(|id| id.ends_with(":agent:0"));
                member.then(|| event["subagent"]["childThreadId"].clone())
            }
            _ => None,
        })
        .unwrap();
    let mut items: Vec<(String, String)> = Vec::new();
    for out in outs {
        let Out::Event(ProviderEvent::TurnItemUpdated { turn_item }) = out else {
            continue;
        };
        let item = to_json(turn_item);
        if item["type"] != "assistant_message" || item["threadId"] != child {
            continue;
        }
        let (id, text) = (
            item["id"].as_str().unwrap().to_owned(),
            item["text"].as_str().unwrap_or_default().to_owned(),
        );
        match items.iter_mut().find(|(seen, _)| *seen == id) {
            Some(entry) => entry.1 = text,
            None => items.push((id, text)),
        }
    }
    items.into_iter().map(|(_, text)| text).collect()
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("conn-claude-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// `ClaudeAdapterV2.test.ts` "answers settled workflow members from a transcript, or the
/// snapshot excerpt": a line Claude flushes after the member settled shows on the next settled
/// snapshot ("A1 continued"); a member without a transcript shows the excerpt, then its
/// transcript once it appears.
#[test]
fn a_late_transcript_line_shows_on_the_next_settled_snapshot() {
    let dir = scratch("late-line");
    let file = dir.join("agent-a1.jsonl");
    append(
        &file,
        &transcript_line("wf-line-3", "end_turn", "A1 from the transcript"),
    );
    let (mut mapper, mut outs) = member_workflow(&dir);
    let mut reads = 0;
    let mut nothing = |_| {};
    let step = mapper.handle(member_progress("p-1", Some("A1 excerpt")));
    outs.extend(import_reads(&mut mapper, step, &mut reads, &mut nothing));
    assert_eq!(member_answers(&outs), ["A1 from the transcript"]);
    append(
        &file,
        &transcript_line("wf-line-4", "end_turn", "A1 continued"),
    );
    let step = mapper.handle(member_progress("p-2", Some("A1 excerpt")));
    let stale = step.iter().find_map(|o| match o {
        Out::ReadMemberTranscript(member) => Some(member.clone()),
        _ => None,
    });
    outs.extend(import_reads(&mut mapper, step, &mut reads, &mut nothing));
    assert_eq!(
        member_answers(&outs),
        ["A1 from the transcript", "A1 continued"]
    );
    // A late result for a cursor that has moved on since is dropped.
    let stale = stale.unwrap();
    let read = crate::session::read_member_transcript(&stale, &stale.dir);
    assert!(mapper.member_transcript(stale, read).is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `WORKFLOW_MEMBER_TRANSCRIPT_FLUSH_MS`: when the coordinator ends while a settled member's
/// reply is not in its transcript yet, the reader waits out the flush window once and reads
/// again before it falls back to the excerpt.
#[test]
fn a_final_flush_after_the_coordinator_ends_shows_the_answer() {
    let dir = scratch("final-flush");
    let file = dir.join("agent-a1.jsonl");
    append(
        &file,
        &transcript_line("wf-line-1", "tool_use", "Let me look."),
    );
    let (mut mapper, mut outs) = member_workflow(&dir);
    let mut reads = 0;
    let step = mapper.handle(member_progress("p-1", Some("Looks good")));
    outs.extend(import_reads(&mut mapper, step, &mut reads, &mut |_| {}));
    let step = mapper.handle(coordinator_done());
    let mut flush = |n: usize| {
        if n == 2 {
            append(
                &file,
                &transcript_line("wf-line-2", "end_turn", "FINAL ANSWER"),
            );
        }
    };
    outs.extend(import_reads(&mut mapper, step, &mut reads, &mut flush));
    assert_eq!(member_answers(&outs), ["Let me look.", "FINAL ANSWER"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `ClaudeAdapterV2.ts` shows the progress excerpt only when the attempt showed no transcript
/// text: a read the byte bound cut short still shows its answers and no excerpt.
#[test]
fn a_byte_truncated_transcript_shows_no_excerpt() {
    let dir = scratch("byte-truncated");
    let file = dir.join("agent-a1.jsonl");
    let filler = "x".repeat(5 * 1024 * 1024);
    append(&file, &transcript_line("wf-line-1", "end_turn", &filler));
    append(&file, &transcript_line("wf-line-2", "end_turn", &filler));
    append(
        &file,
        &transcript_line("wf-line-3", "end_turn", "FINAL ANSWER"),
    );
    let (mut mapper, mut outs) = member_workflow(&dir);
    let step = mapper.handle(member_progress("p-1", Some("Looks good")));
    outs.extend(import_reads(&mut mapper, step, &mut 0, &mut |_| {}));
    let answers = member_answers(&outs);
    assert_eq!(answers.last().map(String::as_str), Some("FINAL ANSWER"));
    assert!(!answers.iter().any(|a| a.starts_with("Partial answer")));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_full_steer_queue_preserves_every_accepted_message_receipt() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("steer"), "first", "full-access"),
        "default",
    );
    for i in 0..64 {
        assert!(
            !mapper
                .steer_sent(&format!("uuid-{i}"), &format!("msg-{i}"))
                .is_empty()
        );
    }
    assert!(mapper.steer_sent("excess", "unsent").is_empty());
    let first = mapper.handle(Inbound::from_value(
        json!({"type":"command_lifecycle","command_uuid":"uuid-0","state":"started"}),
    ));
    assert!(first.iter().any(|out| matches!(
        out,
        Out::Event(ProviderEvent::SteerUpdated {
            status: conn_provider::SteerStatus::Completed,
            ..
        })
    )));
    assert!(!mapper.steer_sent("retry", "unsent").is_empty());
}

#[test]
fn the_previous_result_cannot_acknowledge_an_unread_steer() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("steer"), "first", "full-access"),
        "default",
    );
    mapper.set_prompt_uuid("first");
    mapper.steer_sent("second", "second-item");
    let result = |id: &str| {
        Inbound::from_value(
            json!({"type":"result","subtype":"success","is_error":false,"user_message_uuids":[id],"result":"ok"}),
        )
    };
    let first = mapper.handle(result("first"));
    assert!(mapper.turn_active());
    assert!(!first.iter().any(|out| matches!(
        out,
        Out::Event(ProviderEvent::SteerUpdated { .. } | ProviderEvent::TurnTerminal(_))
    )));
    let accepted = mapper.handle(Inbound::from_value(
        json!({"type":"command_lifecycle","command_uuid":"second","state":"started"}),
    ));
    assert!(accepted.iter().any(|out| matches!(
        out,
        Out::Event(ProviderEvent::SteerUpdated {
            status: conn_provider::SteerStatus::Completed,
            ..
        })
    )));
    let last = mapper.handle(result("second"));
    assert!(
        last.iter()
            .any(|out| matches!(out, Out::Event(ProviderEvent::TurnTerminal(_))))
    );
}

#[test]
fn provider_safety_denials_and_user_ask_rules_remain_distinct() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("test"), "test", "full-access"),
        "bypassPermissions",
    );
    let mut params = json!({"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"fixture"},"tool_use_id":"test","decision_reason":"Dangerous rm warning"});
    let frame = |request: Value| {
        Inbound::from_value(
            json!({"type":"control_request","request_id":"fixture","request":request}),
        )
    };
    let denied = mapper.handle(frame(params.clone()));
    assert!(
        denied
            .iter()
            .any(|o| matches!(o,Out::Write(line) if line.contains("\"behavior\":\"deny\"")))
    );
    params["matched_ask_rule"] = json!({"rule":"Bash(fixture)"});
    let asks = mapper.handle(frame(params));
    assert!(
        asks.iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::RuntimeRequestUpdated { .. })))
    );
}

#[test]
fn a_successful_native_rename_publishes_the_new_app_title_once() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(
            1,
            &provider_thread("native"),
            "/rename New title",
            "full-access",
        ),
        "default",
    );
    let event = mapper.handle(Inbound::from_value(
        json!({"type":"system","subtype":"session_title_changed","title":" New title "}),
    ));
    assert!(
        !event
            .iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::AppThreadCreated { .. })))
    );
    let result = mapper.handle(Inbound::from_value(
        json!({"type":"result","subtype":"success","is_error":false,"local_command":"rename"}),
    ));
    assert!(result.iter().any(|o|matches!(o,Out::Event(ProviderEvent::AppThreadCreated{app_thread,..}) if app_thread.title=="New title")));
}

#[test]
fn the_final_main_model_iteration_sets_the_context_window() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.begin_turn(
        &turn_input(1, &provider_thread("advisor"), "test", "full-access"),
        "default",
    );
    let event=mapper.handle(Inbound::from_value(json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"a","model":"claude-opus","usage":{
        "input_tokens":1089209,"iterations":[{"type":"message","input_tokens":500000},{"type":"message","input_tokens":545100,"output_tokens":96},{"type":"advisor","input_tokens":543000}]}}}})));
    assert!(event.iter().any(|out|matches!(out,Out::Event(ProviderEvent::ProviderTurnUpdated{provider_turn,..}) if to_json(provider_turn)["tokenUsage"]["usedTokens"]==545196)));
}

#[test]
fn explicit_compaction_window_reaches_normal_and_post_compaction_usage() {
    for (window, threshold) in [
        (None, None),
        (Some(120_000), Some(87_000)),
        (Some(1_000_000), None),
    ] {
        let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
        mapper.auto_compact_window = window;
        let mut input = turn_input(1, &provider_thread("compact"), "test", "full-access");
        input.context_window = Some(200_000);
        mapper.begin_turn(&input, "default");
        for frame in [
            json!({"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{
                "id":"a","model":"claude-sonnet","usage":{"input_tokens":54}}}}),
            json!({"type":"system","subtype":"compact_boundary","uuid":"b",
                "compact_metadata":{"trigger":"auto","pre_tokens":54,"post_tokens":10}}),
        ] {
            let usage = mapper
                .handle(Inbound::from_value(frame))
                .into_iter()
                .find_map(|out| {
                    if let Out::Event(ProviderEvent::ProviderTurnUpdated {
                        provider_turn, ..
                    }) = out
                    {
                        to_json(&provider_turn).get("tokenUsage").cloned()
                    } else {
                        None
                    }
                })
                .expect("root token usage");
            assert_eq!(usage["autoCompactThreshold"].as_u64(), threshold);
        }
    }
}

#[test]
fn custom_model_usage_waits_for_its_reported_capacity() {
    let config = crate::ClaudeConfig {
        model_manifest: crate::catalog::tests::hub(),
        ..Default::default()
    }
    .with_instance(Some(&json!({"config":{
        "customModels":["orbit-model", "sonnet"], "autoCompactWindow":"300000",
    }})));
    let models = crate::catalog::turn_models(&config);
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    mapper.set_catalog(models);
    mapper.auto_compact_window = config.auto_compact_window;

    let frame = || {
        Inbound::from_value(
            json!({"type":"assistant","uuid":"root","parent_tool_use_id":null,
        "message":{"id":"assistant","model":"upstream-deployment","content":[],"usage":{"input_tokens":54}}}),
        )
    };
    let result = |capacities| {
        Inbound::from_value(json!({"type":"result","subtype":"success","is_error":false,
        "modelUsage":capacities,"usage":{},"result":"ok","num_turns":1,"total_cost_usd":0}))
    };
    let usage = |outputs: Vec<Out>| {
        outputs
            .into_iter()
            .find_map(|o| match o {
                Out::Event(ProviderEvent::ProviderTurnUpdated { provider_turn, .. }) => {
                    to_json(&provider_turn).get("tokenUsage").cloned()
                }
                _ => None,
            })
            .expect("a context usage update")
    };
    let cases = [
        // The deployment name on an assistant message does not identify the selected API model.
        (
            "orbit-model",
            json!(null),
            json!({"upstream-deployment":{"contextWindow":200000}, "orbit-model":{"contextWindow":500000}}),
            json!(500000),
        ),
        // A preceding result's capacity persists across turns on the same session.
        (
            "orbit-model",
            json!(500000),
            json!({"orbit-model":{"contextWindow":250000}}),
            json!(250000),
        ),
        // A custom model with a family's name starts with unknown capacity.
        (
            "sonnet",
            json!(null),
            json!({"sonnet":{"contextWindow":300000}}),
            json!(300000),
        ),
        // The Hub's models keep its capacity when the result supplies a different one.
        (
            "claude-opus-5-5",
            json!(1000000),
            json!({"claude-opus-5-5":{"contextWindow":199999}}),
            json!(1000000),
        ),
    ];
    for (i, (slug, initial_max, reported, final_max)) in (1..).zip(cases) {
        let mut input = turn_input(i, &provider_thread("compact"), "test", "full-access");
        input.model_selection.model = json!(slug);
        input.context_window = config
            .model_manifest
            .model("claudeAgent", slug)
            .and_then(|m| m.context_window);
        mapper.begin_turn(&input, "default");
        let start = usage(mapper.handle(frame()));
        assert_eq!(
            start.get("maxTokens"),
            Some(&initial_max),
            "{slug} first message"
        );
        assert_eq!(
            start.get("autoCompactThreshold"),
            Some(&json!(267_000)),
            "{slug} first message"
        );
        let updated = usage(mapper.handle(result(reported)));
        assert_eq!(updated.get("maxTokens"), Some(&final_max), "{slug} result");
        let threshold = (final_max.as_u64().unwrap() > 300_000).then(|| json!(267_000));
        assert_eq!(
            updated.get("autoCompactThreshold"),
            threshold.as_ref(),
            "{slug} result"
        );
    }
}

/// Upstream's "measures $model outside the catalog against the window Claude reports" (#46029).
#[test]
fn a_1m_model_outside_the_catalog_learns_the_window_reported_without_its_suffix() {
    let cases = [
        ("gateway-model", "gateway-model"),
        ("gateway-model[1m]", "gateway-model[1m]"),
        // Claude Code drops `[1m]` from a Claude model id and reports usage under that id.
        ("gateway/claude-opus-5-5[1m]", "gateway/claude-opus-5-5"),
        ("gateway/claude-opus-5-5[1M]", "gateway/claude-opus-5-5"),
    ];
    for (i, (model, reported_as)) in (1..).zip(cases) {
        let config = crate::ClaudeConfig::default().with_instance(Some(&json!({"config":{
            "customModels":[model],
        }})));
        let models = crate::catalog::turn_models(&config);
        let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
        mapper.set_catalog(models);
        let mut input = turn_input(i, &provider_thread("window"), "Continue.", "full-access");
        input.model_selection.model = json!(model);
        mapper.begin_turn(&input, "default");
        mapper.handle(Inbound::from_value(
            json!({"type":"assistant","uuid":"root",
            "parent_tool_use_id":null,"message":{"id":"msg_gateway","model":reported_as,
            "content":[],"usage":{"input_tokens":9667,"output_tokens":2}}}),
        ));
        let outputs = mapper.handle(Inbound::from_value(json!({
            "type":"result","subtype":"success","is_error":false,"usage":{},"result":"ok",
            "num_turns":1,"total_cost_usd":0,
            "modelUsage":{reported_as:{"inputTokens":9667,"outputTokens":2,"contextWindow":1_048_576}},
        })));
        let usage = outputs
            .into_iter()
            .find_map(|o| match o {
                Out::Event(ProviderEvent::ProviderTurnUpdated { provider_turn, .. }) => {
                    to_json(&provider_turn).get("tokenUsage").cloned()
                }
                _ => None,
            })
            .expect("a context usage update");
        assert_eq!(usage["maxTokens"], json!(1_048_576), "{model}");
    }
}

#[test]
fn a_command_finishing_during_the_final_reply_keeps_its_wake() {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    let t = provider_thread("late");
    m.begin_turn(&turn_input(1, &t, "start", "full-access"), "default");
    for frame in [
        json!({"type":"system","subtype":"task_started","task_id":"bg","tool_use_id":"tool","description":"sleep","is_backgrounded":true,"task_type":"local_bash","session_id":"s"}),
        json!({"type":"system","subtype":"task_notification","task_id":"bg","tool_use_id":"tool","status":"completed","summary":"done","session_id":"s"}),
        json!({"type":"assistant","parent_tool_use_id":null,"uuid":"a","message":{"id":"m","content":[{"type":"text","text":"Final reply"}]}}),
        json!({"type":"result","subtype":"success","is_error":false,"terminal_reason":"completed","result":"Final reply","duration_ms":1,"duration_api_ms":1,"num_turns":1,"usage":{},"modelUsage":{},"total_cost_usd":0}),
    ] {
        m.handle(Inbound::from_value(frame));
    }
    assert!(m.has_pending_background_work());
    m.begin_continuation(&turn_input(2, &t, "continue", "full-access"), "default");
    assert!(!m.has_pending_background_work());
}

fn stopped_task() -> Value {
    json!({"type":"system","subtype":"task_notification","task_id":"old","status":"stopped",
        "summary":"Background shell command didn't finish before the previous session ended"})
}

fn empty_task_report() -> Value {
    json!({"type":"result","subtype":"success","is_error":false,"num_turns":0,
        "stop_reason":null,"duration_api_ms":0,"origin":{"kind":"task-notification"},"result":""})
}

fn first_resumed_turn() -> Mapper<FixedEnv> {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    let mut input = turn_input(1, &provider_thread("resumed"), "hello again", "full-access");
    input.native_thread_has_turns = Some(true);
    m.begin_turn(&input, "default");
    m.new_process_with_ledger(1, None);
    m
}

/// SDK 0.3.321 with Claude Code 2.1.337 and 2.1.346, immediate prompt after
/// a cold resume. The old command has no task_started in this process.
#[test]
fn an_empty_task_report_after_queue_ack_waits_for_the_echoed_reply() {
    for version in ["2.1.337", "2.1.346"] {
        let mut m = first_resumed_turn();
        m.set_prompt_uuid("P");
        for frame in [
            stopped_task(),
            json!({"type":"command_lifecycle","state":"queued","command_uuid":"P"}),
            json!({"type":"system","subtype":"init","session_id":"resumed","claude_code_version":version}),
            empty_task_report(),
            json!({"type":"command_lifecycle","state":"started","command_uuid":"P"}),
            json!({"type":"system","subtype":"init","session_id":"resumed","claude_code_version":version,"user_message_uuid":"P"}),
            json!({"type":"assistant","parent_tool_use_id":null,"uuid":"a",
                   "message":{"id":"m","content":[{"type":"text","text":"REPLY_OK"}]}}),
        ] {
            let out = m.handle(Inbound::from_value(frame));
            assert!(m.turn_active(), "{version}: early terminal {out:?}");
        }
        let out = m.handle(Inbound::from_value(
            json!({"type":"result","subtype":"success",
            "is_error":false,"num_turns":1,"stop_reason":"end_turn","result":"REPLY_OK",
            "terminal_reason":"completed","user_message_uuid":"P","user_message_uuids":["P"]}),
        ));
        assert!(
            out.iter()
                .any(|o| matches!(o, Out::Event(ProviderEvent::TurnTerminal(_))))
        );
    }
}

/// Vary the timing of the recorded empty report. The query can start while
/// Conn Server has opened the turn but has yet to offer its prompt.
#[test]
fn an_empty_task_report_before_prompt_offer_cannot_finish_the_turn() {
    let mut m = first_resumed_turn();
    m.handle(Inbound::from_value(stopped_task()));
    m.handle(Inbound::from_value(
        json!({"type":"system","subtype":"init","session_id":"resumed"}),
    ));
    let out = m.handle(Inbound::from_value(empty_task_report()));
    assert!(m.turn_active(), "early terminal {out:?}");
    m.set_prompt_uuid("P");
    m.handle(Inbound::from_value(
        json!({"type":"result","subtype":"success",
        "num_turns":1,"result":"Immediate reply","user_message_uuid":"P"}),
    ));
    assert!(!m.turn_active());
}

/// Synthetic no-echo variant. An empty task report cannot complete a pending
/// retry. The next ordinary result can still finish the prompt.
#[test]
fn an_empty_task_report_without_queue_ack_keeps_the_retry_open() {
    let mut m = first_resumed_turn();
    m.set_prompt_uuid("P");
    m.handle(Inbound::from_value(stopped_task()));
    m.handle(Inbound::from_value(
        json!({"type":"system","subtype":"api_retry",
        "attempt":1,"max_retries":10,"retry_delay_ms":500,"error_status":429,"error":"rate_limit"}),
    ));
    assert!(m.retry_active());
    let out = m.handle(Inbound::from_value(empty_task_report()));
    assert!(m.retry_active(), "premature recovery or terminal {out:?}");
    m.handle(Inbound::from_value(
        json!({"type":"assistant","uuid":"a","message":{"id":"m",
        "content":[{"type":"text","text":"Immediate reply"}]}}),
    ));
    assert!(!m.retry_active());
    assert!(m.turn_active());
    m.handle(Inbound::from_value(
        json!({"type":"result","subtype":"success",
        "num_turns":1,"result":"Immediate reply"}),
    ));
    assert!(!m.turn_active());
}

#[test]
fn immediate_results_on_resume_still_finish_the_prompt() {
    let mut echoed = empty_task_report();
    echoed["user_message_uuid"] = json!("P");
    let wake = json!({"type":"result","subtype":"success","num_turns":1,
        "origin":{"kind":"task-notification"},"result":"Wake"});
    let compact = json!({"type":"result","subtype":"success","num_turns":0,
        "result":"","local_command":"compact"});
    let mut failed = empty_task_report();
    failed["is_error"] = json!(true);
    let mut nonempty = empty_task_report();
    nonempty["result"] = json!("Immediate reply");
    for (child, result) in [
        (false, compact),
        (false, echoed),
        (false, failed),
        (false, nonempty),
        (false, wake.clone()),
        (true, wake),
    ] {
        let mut m = first_resumed_turn();
        m.set_prompt_uuid("P");
        if child {
            m.handle(Inbound::from_value(json!({"type":"system","subtype":"task_started",
                "task_id":"child","task_type":"local_agent","tool_use_id":"tool","is_backgrounded":true})));
            assert!(m.has_pending_background_work());
        }
        let out = m.handle(Inbound::from_value(result.clone()));
        assert!(
            out.iter()
                .any(|o| matches!(o, Out::Event(ProviderEvent::TurnTerminal(_)))),
            "child {child}: {result}"
        );
    }
}

/// A resumed CLI first reports a background task its previous process left unfinished: a
/// synthetic `task-notification` result with no prompt echo, before the prompt's own output.
/// On a fresh process the echo mode is unknown; the notification still belongs to another
/// turn, so the user's run waits for the real reply and no continuation is asked for.
#[test]
fn a_resumed_clis_orphan_task_notification_leaves_the_run_for_the_reply() {
    for num_turns in [0, 1] {
        let mut m = Mapper::new(FixedEnv::default(), SESSION);
        m.begin_turn(
            &turn_input(1, &provider_thread("resumed"), "hello again", "full-access"),
            "default",
        );
        m.set_prompt_uuid("prompt");
        let notification = json!({"type":"result","subtype":"success","is_error":false,
            "terminal_reason":"completed","duration_ms":1,"duration_api_ms":1,
            "num_turns":num_turns,"usage":{},"modelUsage":{},"total_cost_usd":0,
            "origin":{"kind":"task-notification"},"queueTranscriptOnly":true,
            "result":"<task-notification><task-id>old-bg</task-id><status>stopped</status><summary>Background command \"sleep 600\" didn't finish before the previous session ended</summary></task-notification>"});
        let reply = json!({"type":"assistant","parent_tool_use_id":null,"uuid":"a",
            "message":{"id":"m","content":[{"type":"text","text":"The real reply"}]}});
        let result = json!({"type":"result","subtype":"success","is_error":false,
            "terminal_reason":"completed","result":"The real reply","duration_ms":1,
            "duration_api_ms":1,"num_turns":1,"usage":{},"modelUsage":{},"total_cost_usd":0,
            "origin":{"kind":"human"}});
        let mut outs = vec![];
        for frame in [
            json!({"type":"system","subtype":"init","session_id":"resumed","model":"claude-sonnet-4-6","tools":[],"mcp_servers":[],"permissionMode":"default","apiKeySource":"none","cwd":"/workspace"}),
            notification,
        ] {
            outs.extend(m.handle(Inbound::from_value(frame)));
        }
        assert!(
            m.turn_active(),
            "num_turns {num_turns}: the notification ended the run"
        );
        assert!(
            !outs
                .iter()
                .any(|o| matches!(o, Out::Event(ProviderEvent::TurnTerminal(_))))
        );
        let mut rest = m.handle(Inbound::from_value(reply));
        rest.extend(m.handle(Inbound::from_value(result)));
        let terminal = rest
            .iter()
            .position(|o| matches!(o, Out::Event(ProviderEvent::TurnTerminal(_))))
            .expect("the reply's result ends the run");
        let answered = rest[..terminal]
            .iter()
            .any(|o| format!("{o:?}").contains("The real reply"));
        assert!(answered, "num_turns {num_turns}: the run shows the reply");
        assert!(
            !outs
                .iter()
                .chain(&rest)
                .any(|o| matches!(o, Out::Event(ProviderEvent::ContinuationRequested(_)))),
            "num_turns {num_turns}: no continuation"
        );
        assert!(!m.turn_active());
    }
}

#[test]
fn a_text_only_hub_limit_preserves_its_reset() {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    m.begin_turn(
        &turn_input(1, &provider_thread("cooldown"), "continue", "full-access"),
        "default",
    );
    let msg = "API Error: Request rejected (429) · All credentials for model claude-opus-5-5 are cooling down via provider claude (reset after 4m 6s)";
    let mut seen = false;
    for f in [
        json!({"type":"assistant","uuid":"a","error":"rate_limit","message":{"id":"m","role":"assistant","content":[{"type":"text","text":msg}]}}),
        json!({"type":"result","subtype":"success","uuid":"r","is_error":true,"terminal_reason":"api_error","api_error_status":429,"result":msg,"duration_ms":1,"duration_api_ms":1,"num_turns":1,"usage":{},"modelUsage":{},"total_cost_usd":0}),
    ] {
        for out in m.handle(Inbound::from_value(f)) {
            if let Out::Event(ProviderEvent::TurnTerminal(t)) = out {
                let failure = to_json(t.failure.as_ref().unwrap());
                assert_eq!(failure["class"], "usage_limit");
                assert_eq!(failure["resetAt"], "1970-01-01T00:04:06.000Z");
                seen = true;
            }
        }
    }
    assert!(seen);
}

#[test]
fn claude_resume_restores_model_ledger_version_boundary() {
    assert!(!crate::mapper::claude_resume_restores_model_ledger(None));
    assert!(!crate::mapper::claude_resume_restores_model_ledger(Some(
        "2.1.111"
    )));
    assert!(!crate::mapper::claude_resume_restores_model_ledger(Some(
        "2.1.279"
    )));
    assert!(crate::mapper::claude_resume_restores_model_ledger(Some(
        "2.1.280"
    )));
    assert!(crate::mapper::claude_resume_restores_model_ledger(Some(
        "2.1.332-rc.1"
    )));
    assert!(crate::mapper::claude_resume_restores_model_ledger(Some(
        "2.2.0"
    )));
    // `compareSemverVersions`: a prerelease of 2.1.280 comes before it; a leading `v` and
    // build metadata are ignored.
    assert!(!crate::mapper::claude_resume_restores_model_ledger(Some(
        "2.1.280-beta.1"
    )));
    assert!(crate::mapper::claude_resume_restores_model_ledger(Some(
        "v2.1.280"
    )));
    assert!(!crate::mapper::claude_resume_restores_model_ledger(Some(
        "v2.1.279"
    )));
    assert!(crate::mapper::claude_resume_restores_model_ledger(Some(
        "2.1.280+build.7"
    )));
}

#[test]
fn blocking_non_goal_stop_hooks_preserve_answer_and_emit_notification() {
    let stop_hook_effects = |events: &[Value]| -> Vec<String> {
        let mut by_id: Vec<(String, String)> = Vec::new();
        for event in events {
            if event["type"] != "turn_item.updated" {
                continue;
            }
            let item = &event["turnItem"];
            let Some(id) = item["id"].as_str() else {
                continue;
            };
            let entry = if item["type"] == "notification" {
                Some(format!(
                    "{}: {}",
                    item["summary"].as_str().unwrap_or_default(),
                    item["detail"].as_str().unwrap_or_default()
                ))
            } else if item["type"] == "assistant_message" && item["phase"] == "final_answer" {
                Some(format!(
                    "final answer: {}",
                    item["text"].as_str().unwrap_or_default()
                ))
            } else {
                None
            };
            if let Some(label) = entry {
                if let Some(existing) = by_id.iter_mut().find(|(k, _)| k == id) {
                    existing.1 = label;
                } else {
                    by_id.push((id.to_owned(), label));
                }
            }
        }
        by_id.into_iter().map(|(_, v)| v).collect()
    };

    for active_goal in [false, true] {
        let mut m = Mapper::new(FixedEnv::default(), SESSION);
        let t = provider_thread("stop-hook");
        m.begin_turn(
            &turn_input(1, &t, "Check the changes.", "full-access"),
            "default",
        );
        let mut events = Vec::new();
        let mut feed = |frame: Value| {
            for out in m.observe_goal(&frame) {
                if let Out::Event(e) = out {
                    events.push(to_json(&e));
                }
            }
            for out in m.handle(Inbound::from_value(frame)) {
                if let Out::Event(e) = out {
                    events.push(to_json(&e));
                }
            }
        };
        if active_goal {
            feed(json!({
                "type": "assistant", "uuid": "goal-set", "parent_tool_use_id": null,
                "message": {"id": "msg-goal", "model": "<synthetic>", "content": [{"type": "text", "text": "Goal set: all tests pass"}]}
            }));
        }
        feed(json!({
            "type": "assistant", "uuid": "a1", "parent_tool_use_id": null,
            "message": {"id": "msg-1", "content": [{"type": "text", "text": "Here is the answer."}]}
        }));
        feed(json!({
            "type": "user", "uuid": "stop-hook", "parent_tool_use_id": null, "isSynthetic": true,
            "message": {"role": "user", "content": "Stop hook feedback:\n[./check.sh]: Run the formatter before finishing."}
        }));
        feed(json!({
            "type": "assistant", "uuid": "a2", "parent_tool_use_id": null,
            "message": {"id": "msg-2", "content": [{"type": "text", "text": "The formatter has run."}]}
        }));
        // Without a uuid on the synthetic user frame: still gets unique ids per hook.
        feed(json!({
            "type": "user", "parent_tool_use_id": null, "isSynthetic": true,
            "message": {"role": "user", "content": [{"type": "text", "text": "Stop hook feedback:\n[./check.sh]: Run the linter."}]}
        }));
        feed(json!({
            "type": "assistant", "uuid": "a3", "parent_tool_use_id": null,
            "message": {"id": "msg-3", "content": [{"type": "text", "text": "The linter has run."}]}
        }));
        feed(json!({
            "type": "user", "parent_tool_use_id": null, "isSynthetic": true,
            "message": {"role": "user", "content": "Stop hook feedback:\n[./check.sh]: Run the tests."}
        }));
        feed(json!({
            "type": "assistant", "uuid": "a4", "parent_tool_use_id": null,
            "message": {"id": "msg-4", "content": [{"type": "text", "text": "The tests pass."}]}
        }));
        feed(json!({
            "type": "result", "subtype": "success", "is_error": false, "terminal_reason": "completed",
            "result": "The tests pass.", "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1,
            "usage": {}, "modelUsage": {}, "total_cost_usd": 0
        }));
        assert_eq!(
            stop_hook_effects(&events),
            vec![
                "final answer: Here is the answer.",
                "Stop hook asked Claude to continue: [./check.sh]: Run the formatter before finishing.",
                "final answer: The formatter has run.",
                "Stop hook asked Claude to continue: [./check.sh]: Run the linter.",
                "final answer: The linter has run.",
                "Stop hook asked Claude to continue: [./check.sh]: Run the tests.",
            ],
            "active_goal={active_goal}"
        );
    }

    // Matching goal feedback does not emit a non-goal Stop hook notification.
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    let t = provider_thread("goal-hook");
    m.begin_turn(&turn_input(1, &t, "Work", "full-access"), "default");
    let mut events = Vec::new();
    for frame in [
        json!({
            "type": "assistant", "uuid": "goal-set", "parent_tool_use_id": null,
            "message": {"id": "msg-goal", "model": "<synthetic>", "content": [{"type": "text", "text": "Goal set: all tests pass"}]}
        }),
        json!({
            "type": "assistant", "uuid": "a1", "parent_tool_use_id": null,
            "message": {"id": "msg-1", "content": [{"type": "text", "text": "Checking"}]}
        }),
        json!({
            "type": "user", "uuid": "goal-fb", "parent_tool_use_id": null, "isSynthetic": true,
            "message": {"role": "user", "content": "Stop hook feedback:\n[all tests pass]: 1 test still failing."}
        }),
        json!({
            "type": "result", "subtype": "success", "is_error": false, "terminal_reason": "completed",
            "result": "Done", "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1,
            "usage": {}, "modelUsage": {}, "total_cost_usd": 0
        }),
    ] {
        for out in m.observe_goal(&frame) {
            if let Out::Event(e) = out {
                events.push(to_json(&e));
            }
        }
        for out in m.handle(Inbound::from_value(frame)) {
            if let Out::Event(e) = out {
                events.push(to_json(&e));
            }
        }
    }
    assert!(stop_hook_effects(&events).is_empty(), "{events:?}");
}

#[test]
fn plan_ids_live_with_the_turn_and_do_not_persist_after_finalize() {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    let t = provider_thread("plan-scope");
    let todo_frame = json!({
        "type": "assistant", "uuid": "a1", "parent_tool_use_id": null,
        "message": {
            "id": "m1",
            "content": [{"type": "tool_use", "id": "todo-1", "name": "TodoWrite", "input": {
                "todos": [{"content": "Step 1", "status": "in_progress"}]
            }}]
        }
    });
    let result_frame = json!({
        "type": "result", "subtype": "success", "is_error": false, "terminal_reason": "completed",
        "result": "ok", "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1,
        "usage": {}, "modelUsage": {}, "total_cost_usd": 0
    });
    m.begin_turn(&turn_input(1, &t, "first", "full-access"), "default");
    let first_outs = m.handle(Inbound::from_value(todo_frame.clone()));
    let first_plan_id = first_outs
        .iter()
        .find_map(|o| match o {
            Out::Event(ProviderEvent::PlanUpdated { plan }) => Some(to_json(plan)["id"].clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(m.held_sizes()[4], 1);
    m.handle(Inbound::from_value(result_frame));
    assert_eq!(m.held_sizes()[4], 0, "plan_ids drop with the turn");

    m.begin_turn(&turn_input(2, &t, "second", "full-access"), "default");
    let second_outs = m.handle(Inbound::from_value(todo_frame));
    let second_plan_id = second_outs
        .iter()
        .find_map(|o| match o {
            Out::Event(ProviderEvent::PlanUpdated { plan }) => {
                let p = to_json(plan);
                (p["status"] == "active").then(|| p["id"].clone())
            }
            _ => None,
        })
        .unwrap();
    assert_ne!(first_plan_id, second_plan_id);
}

#[test]
fn claude_5_1_thinking_before_a_tool_call_shows_as_assistant_text() {
    // Upstream 6ba17d97a1: default display sends the first pre-tool thinking block empty;
    // a blank update is never promoted.
    // Model, thinking texts, then each shown item's type and text.
    type Case = (
        &'static str,
        &'static [&'static str],
        &'static [(&'static str, &'static str)],
    );
    const UPDATE: &str = "Found it: the memory file is the cause.";
    let cases: [Case; 4] = [
        (
            "claude-opus-5-5",
            &["", UPDATE],
            &[("assistant_message", UPDATE)],
        ),
        ("claude-opus-5", &["", UPDATE], &[("reasoning", UPDATE)]),
        (
            "claude-opus-5-5",
            &["Planning the check", " \n "],
            &[("reasoning", "Planning the check")],
        ),
        (
            "claude-sonnet-5-1-20261101",
            &["Planning the check", UPDATE],
            &[
                ("reasoning", "Planning the check"),
                ("assistant_message", UPDATE),
            ],
        ),
    ];
    for (model, texts, expected) in cases {
        let mut m = Mapper::new(FixedEnv::default(), SESSION);
        let t = provider_thread("thinking-before-tool");
        m.begin_turn(
            &turn_input(1, &t, "Check the file", "full-access"),
            "default",
        );
        let snapshot = |uuid: String, content: Value| {
            json!({
                "type": "assistant", "uuid": uuid, "parent_tool_use_id": null,
                "message": {"id": "reply-message", "model": model, "content": content}
            })
        };
        let mut frames: Vec<Value> = texts
            .iter()
            .enumerate()
            .map(|(i, thinking)| {
                snapshot(
                    format!("thinking-snapshot-{i}"),
                    json!([{"type": "thinking", "thinking": thinking, "signature": "sig"}]),
                )
            })
            .collect();
        frames.push(snapshot(
            "tool-snapshot".into(),
            json!([{"type": "tool_use", "id": "tool-1", "name": "Bash", "input": {"command": "ls"}}]),
        ));
        let mut latest: Vec<(String, Value)> = Vec::new();
        for frame in frames {
            for out in m.handle(Inbound::from_value(frame)) {
                let Out::Event(e) = out else { continue };
                let event = to_json(&e);
                let item = &event["turnItem"];
                if event["type"] != "turn_item.updated"
                    || !(item["type"] == "reasoning" || item["type"] == "assistant_message")
                {
                    continue;
                }
                let id = item["id"].as_str().unwrap().to_owned();
                match latest.iter_mut().find(|(k, _)| *k == id) {
                    Some(slot) => slot.1 = item.clone(),
                    None => latest.push((id, item.clone())),
                }
            }
        }
        let shown: Vec<(&str, &str)> = latest
            .iter()
            .map(|(_, i)| (i["type"].as_str().unwrap(), i["text"].as_str().unwrap()))
            .collect();
        assert_eq!(shown, expected, "{model}");
    }
}

#[test]
fn an_unmarked_task_result_settles_a_prompt_only_before_echo_support_is_known() {
    for (acknowledged, echo, settled) in [
        (false, None, true),
        (true, None, false),
        (false, Some("other"), false),
        (true, Some("prompt"), true),
    ] {
        let mut m = Mapper::new(FixedEnv::default(), SESSION);
        m.begin_turn(
            &turn_input(1, &provider_thread("queued"), "stop", "full-access"),
            "default",
        );
        m.set_prompt_uuid("prompt");
        if acknowledged {
            m.handle(Inbound::from_value(
                json!({"type":"command_lifecycle","command_uuid":"prompt","state":"started"}),
            ));
        }
        let out = m.handle(Inbound::from_value(json!({
            "type":"result","subtype":"success","num_turns":1,"result":"Stopped",
            "origin":{"kind":"task-notification"},"user_message_uuid":echo
        })));
        assert_eq!(
            out.iter()
                .any(|o| matches!(o, Out::Event(ProviderEvent::TurnTerminal(_)))),
            settled
        );
        assert_eq!(m.turn_active(), !settled);
    }
}

fn retrying_mapper() -> Mapper<FixedEnv> {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    m.begin_turn(
        &turn_input(1, &provider_thread("retry"), "try", "full-access"),
        "default",
    );
    m.handle(Inbound::from_value(json!({"type":"system","subtype":"api_retry",
        "attempt":10,"max_retries":10,"retry_delay_ms":500,"error_status":429,"error":"rate_limit"})));
    assert!(m.retry_active());
    m
}

#[test]
fn a_synthetic_limit_keeps_the_retry_for_the_failed_terminal() {
    for (message, reset) in [
        ("API Error: 429", Value::Null),
        (
            "API Error: Request rejected (429) · All credentials for model opus are cooling down (reset after 1m)",
            json!("1970-01-01T00:01:00.000Z"),
        ),
    ] {
        let mut m = retrying_mapper();
        m.handle(Inbound::from_value(
            json!({"type":"assistant","uuid":"a","error":"rate_limit",
            "message":{"id":"m","model":"<synthetic>","content":[{"type":"text","text":message}]}}),
        ));
        assert!(m.retry_active());
        let out = m.handle(Inbound::from_value(
            json!({"type":"result","subtype":"success",
            "is_error":true,"terminal_reason":"api_error","api_error_status":429,"result":message}),
        ));
        let terminal = out
            .iter()
            .find_map(|o| match o {
                Out::Event(ProviderEvent::TurnTerminal(t)) => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(terminal.retry.as_ref().unwrap().attempt, 10);
        let failure = to_json(terminal.failure.as_ref().unwrap());
        assert_eq!(failure["class"], "usage_limit");
        assert_eq!(failure["code"], "api_error_429");
        assert_eq!(failure.get("resetAt"), Some(&reset));
        // `turn_failure_roundtrip`: the bare `rate_limit` marker comes with every 429, and the reset time is read from
        // text. Neither makes a passing limit a spent window.
        assert_eq!(failure["reason"], "rate_limited", "{message}");
    }
}

/// `turn_failure_roundtrip`, Claude's half, through the whole mapper: the SDK's structured fields decide the reason.
#[test]
fn turn_failure_roundtrip_keeps_claudes_structured_reason() {
    let window = json!({"rate_limit_info": {"status": "rejected", "rateLimitType": "five_hour"}});
    let event = json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour"}});
    let assistant = |error: &str, params: Value| {
        json!({"type":"assistant","uuid":"a","error":error,"api_error_params":params,
            "message":{"id":"m","model":"<synthetic>","content":[{"type":"text","text":"429 retry later"}]}})
    };
    let result = |status: Value, terminal: &str| {
        json!({"type":"result","subtype":"success","is_error":true,"terminal_reason":terminal,
            "api_error_status":status,"result":"API Error: overloaded, try again"})
    };
    for (frames, end, want) in [
        (
            vec![assistant("rate_limit", Value::Null)],
            result(json!(429), "api_error"),
            "rate_limited",
        ),
        (
            vec![assistant("rate_limit", window)],
            result(json!(429), "api_error"),
            "quota_exhausted",
        ),
        (
            vec![event],
            result(json!(429), "api_error"),
            "quota_exhausted",
        ),
        (
            vec![assistant("rate_limit", Value::Null)],
            result(Value::Null, "api_error"),
            "unknown",
        ),
        (
            vec![assistant("authentication_failed", Value::Null)],
            result(json!(401), "api_error"),
            "auth_failed",
        ),
        (vec![], result(json!(403), "api_error"), "auth_failed"),
        (vec![], result(json!(529), "api_error"), "server_error"),
        (vec![], result(json!(400), "api_error"), "fatal"),
        (
            vec![],
            result(Value::Null, "prompt_too_long"),
            "context_exhausted",
        ),
        (vec![], result(Value::Null, "api_error"), "unknown"),
        (
            vec![
                json!({"type":"system","subtype":"api_retry","attempt":1,"max_retries":10,
                "retry_delay_ms":500,"error_status":null,"error":"unknown"}),
            ],
            result(Value::Null, "api_error"),
            "transport_lost",
        ),
    ] {
        let mut m = Mapper::new(FixedEnv::default(), SESSION);
        m.begin_turn(
            &turn_input(1, &provider_thread("reason"), "try", "full-access"),
            "default",
        );
        for frame in frames {
            m.handle(Inbound::from_value(frame));
        }
        let out = m.handle(Inbound::from_value(end.clone()));
        let failure = out
            .iter()
            .find_map(|o| match o {
                Out::Event(ProviderEvent::TurnTerminal(t)) => t.failure.as_ref().map(to_json),
                _ => None,
            })
            .unwrap();
        assert_eq!(failure["reason"], want, "{end}");
    }
}

#[test]
fn real_assistant_output_recovers_a_retry_once_and_cancellation_stops_it() {
    for (frame, expected) in [
        (
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"m","model":"opus"}}}),
            "completed",
        ),
        (
            json!({"type":"assistant","uuid":"a","message":{"id":"m","model":"opus","content":[]}}),
            "completed",
        ),
        (
            json!({"type":"result","subtype":"error_during_execution","errors":["cancelled"]}),
            "cancelled",
        ),
    ] {
        let mut m = retrying_mapper();
        let mut out = m.handle(Inbound::from_value(frame));
        assert!(!m.retry_active());
        if m.turn_active() {
            out.extend(m.handle(Inbound::from_value(
                json!({"type":"result","subtype":"success","result":"ok"}),
            )));
        }
        let retries: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                Out::Event(ProviderEvent::TurnItemUpdated { turn_item }) => {
                    Some(to_json(turn_item))
                }
                _ => None,
            })
            .filter(|item| item["retry"].is_object())
            .collect();
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0]["status"], expected);
        assert_eq!(
            retries[0]["title"] == "Provider recovered",
            expected == "completed"
        );
    }
}

#[test]
fn claude_auth_failure_keeps_cli_and_api_key_guidance_and_preserves_forbidden_detail() {
    for status in [401, 403] {
        let mut m = Mapper::new(FixedEnv::default(), SESSION);
        m.begin_turn(
            &turn_input(1, &provider_thread("auth"), "hello", "full-access"),
            "default",
        );
        m.handle(Inbound::from_value(
            json!({"type":"assistant","uuid":"a","error":"authentication_failed",
            "message":{"id":"m","model":"<synthetic>","content":[]}}),
        ));
        let out = m.handle(Inbound::from_value(json!({"type":"result","subtype":"success","is_error":true,
            "terminal_reason":"api_error","api_error_status":status,"result":"Access denied by organization"})));
        let failure = out
            .iter()
            .find_map(|o| match o {
                Out::Event(ProviderEvent::TurnTerminal(t)) => t.failure.as_ref().map(to_json),
                _ => None,
            })
            .unwrap();
        assert_eq!(failure["code"], format!("api_error_{status}"));
        let message = failure["message"].as_str().unwrap();
        if status == 403 {
            assert_eq!(message, "Access denied by organization");
        } else {
            assert!(message.contains("claude auth login") && message.contains("API-key"));
            assert!(!message.contains("provider's settings"));
        }
    }
}

#[test]
fn a_claude_401_fails_only_the_first_turn_and_the_next_reply_survives() {
    use conn_provider::TurnStatus;

    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("auth-recovery");
    let mut terminals = Vec::new();
    let mut replies = Vec::new();
    for (n, frames) in [
        (
            1,
            vec![
                json!({"type":"system","subtype":"init","apiKeySource":"none","session_id":"auth-recovery"}),
                json!({"type":"assistant","uuid":"a1","error":"authentication_failed",
                "message":{"id":"m1","model":"<synthetic>","content":[]}}),
                json!({"type":"result","subtype":"success","is_error":true,
                "terminal_reason":"api_error","api_error_status":401,"result":"Unauthorized"}),
            ],
        ),
        (
            2,
            vec![
                json!({"type":"assistant","uuid":"a2","message":{"id":"m2","model":"claude-sonnet-4-6",
                "content":[{"type":"text","text":"Recovered"}]}}),
                json!({"type":"result","subtype":"success","result":"Recovered"}),
            ],
        ),
    ] {
        mapper.begin_turn(&turn_input(n, &thread, "hello", "full-access"), "default");
        for frame in frames {
            for out in mapper.handle(Inbound::from_value(frame)) {
                match out {
                    Out::Event(ProviderEvent::TurnTerminal(t)) => terminals.push(t),
                    Out::Event(ProviderEvent::TurnItemUpdated { turn_item }) => {
                        let item = to_json(&turn_item);
                        if item["type"] == "assistant_message" {
                            replies.push(item["text"].clone());
                        }
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(terminals.len(), n as usize, "one terminal per turn");
    }
    assert_eq!(terminals[0].status, TurnStatus::Failed);
    let failure = to_json(terminals[0].failure.as_ref().expect("401 failure"));
    assert_eq!(failure["code"], "api_error_401");
    assert_eq!(failure["class"], "provider_error");
    assert_eq!(
        failure["message"],
        "Claude could not authenticate. For subscription login, run `claude auth login` on this environment's machine, then start a new thread. For API-key authentication, check this instance's configured credentials."
    );
    assert_eq!(terminals[1].status, TurnStatus::Completed);
    assert!(terminals[1].failure.is_none());
    assert_eq!(replies.last(), Some(&json!("Recovered")));
}

#[test]
fn auto_fallback_is_once_per_matching_native_session_on_an_auto_user_turn() {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    let mut out = Vec::new();
    for (n, native, runtime, expected) in [
        (1, "a", "approval-required", 0),
        (2, "a", "auto", 0),
        (3, "a", "auto", 1),
        (4, "a", "auto", 0),
        (5, "b", "auto", 1),
        (6, "a", "auto", 0),
    ] {
        let input = turn_input(n, &provider_thread(native), "work", runtime);
        if n == 2 {
            m.begin_continuation(&input, "auto");
        } else {
            m.begin_turn(&input, "auto");
        }
        assert!(m.take_auto_fallback("unrelated").is_none());
        if let Some(fallback) = m.take_auto_fallback(native) {
            out.push(fallback.notice(None));
        }
        assert!(m.take_auto_fallback(native).is_none());
        assert_eq!(out.len(), expected, "turn {n}");
        for event in out.drain(..) {
            let Out::Event(ProviderEvent::TurnItemUpdated { turn_item }) = event else {
                panic!()
            };
            let item = to_json(&turn_item);
            assert_eq!(item["type"], "system_notice");
            assert_eq!(item["status"], "completed");
            assert_eq!(item["message"], item["title"]);
            assert!(
                item["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("Asking about each action")
            );
        }
        m.handle(Inbound::from_value(
            json!({"type":"result","subtype":"success","result":"ok"}),
        ));
    }
}

// Background commands that finish while Claude is still replying. Conn Server holds each result for
// the later wake; the held entry is the same command the roster showed.

fn launch(m: &mut Mapper<FixedEnv>, task_id: &str, tool: Option<&str>, description: &str) {
    if let Some(tool) = tool {
        m.handle(Inbound::from_value(json!({
            "type": "assistant", "parent_tool_use_id": null, "uuid": format!("call-{task_id}"),
            "message": {"id": format!("msg-{task_id}"), "content": [{"type": "tool_use",
                "id": tool, "name": "Bash",
                "input": {"command": format!("{description} --{task_id}"), "run_in_background": true}}]},
        })));
    }
    let mut started = json!({
        "type": "system", "subtype": "task_started", "session_id": "s", "task_id": task_id,
        "task_type": "local_bash", "description": description, "is_backgrounded": true,
    });
    if let Some(tool) = tool {
        started["tool_use_id"] = json!(tool);
    }
    m.handle(Inbound::from_value(started));
    if let Some(tool) = tool {
        m.handle(Inbound::from_value(json!({
            "type": "user", "parent_tool_use_id": null, "uuid": format!("result-{task_id}"),
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tool,
                "content": format!("Command running in background with ID: {task_id}")}]},
        })));
    }
}

/// The roster entry of a command launched by [`launch`] with a tool call.
fn launched(task_id: &str, tool: &str, description: &str) -> Value {
    json!({
        "taskId": task_id, "kind": "command", "description": description,
        "nativeItemId": tool, "itemId": ids::turn_item_from_item(DRIVER, tool),
        "sourceThreadId": THREAD, "command": format!("{description} --{task_id}"),
    })
}

fn awaited(mut task: Value) -> Value {
    task["awaited"] = json!(true);
    task
}

fn reply_text(uuid: &str, text: &str) -> Value {
    json!({"type": "assistant", "parent_tool_use_id": null, "uuid": uuid,
        "message": {"id": format!("msg-{uuid}"), "content": [{"type": "text", "text": text}]}})
}

fn finished(task_id: &str, tool: Option<&str>, status: &str) -> Value {
    let mut frame = json!({"type": "system", "subtype": "task_notification", "session_id": "s",
        "task_id": task_id, "status": status, "summary": format!("{task_id} {status}")});
    if let Some(tool) = tool {
        frame["tool_use_id"] = json!(tool);
    }
    frame
}

fn final_result(text: &str) -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false,
        "terminal_reason": "completed", "result": text, "duration_ms": 1,
        "duration_api_ms": 1, "num_turns": 1, "usage": {}, "modelUsage": {}, "total_cost_usd": 0})
}

/// Claude's wake after the turn: a new turn of its own, with no turn of ours running.
fn wake_turn(m: &mut Mapper<FixedEnv>) -> Vec<Value> {
    let mut outs = m.handle(Inbound::from_value(
        json!({"type": "system", "subtype": "init",
        "session_id": "s", "cwd": "/workspace", "tools": [], "model": "claude-sonnet-4-6"}),
    ));
    outs.extend(m.handle(Inbound::from_value(reply_text("wake", "Back to it."))));
    outs.iter()
        .filter_map(|o| match o {
            Out::Event(e @ ProviderEvent::ContinuationRequested(_)) => Some(to_json(e)),
            _ => None,
        })
        .collect()
}

/// The roster as published right now, through the real marking call (it publishes on a match).
fn roster_now(m: &mut Mapper<FixedEnv>, thread: &Value, live: &str) -> Value {
    let (matched, outs) = m.await_background_tasks(thread, &[live.to_string()], true);
    assert_eq!(matched, vec![live.to_string()]);
    last_roster(&outs).unwrap()
}

fn task<'a>(roster: &'a Value, task_id: &str) -> Option<&'a Value> {
    roster.as_array()?.iter().find(|t| t["taskId"] == task_id)
}

#[test]
fn a_background_result_during_publication_cannot_settle_the_registered_prompt() {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    m.begin_prompt(
        &turn_input(1, &provider_thread("s"), "next", "full-access"),
        "default",
        "next-prompt",
    );
    assert!(m.start_pending());
    let out = m.handle(Inbound::from_value(final_result(
        "background command completed",
    )));
    assert!(m.turn_active());
    assert!(
        !out.iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::TurnTerminal(_))))
    );
    let task_out = m.handle(Inbound::from_value(json!({
        "type": "result",
        "subtype": "success",
        "num_turns": 1,
        "result": "Stopped",
        "origin": {"kind": "task-notification"},
    })));
    assert!(m.turn_active());
    assert!(
        !task_out
            .iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::TurnTerminal(_))))
    );
    m.submitting_prompt("other-prompt");
    assert!(m.start_pending());
    m.submitting_prompt("next-prompt");
    assert!(!m.start_pending());
    let out = m.handle(Inbound::from_value(final_result("real reply")));
    assert!(
        out.iter()
            .any(|o| matches!(o, Out::Event(ProviderEvent::TurnTerminal(_))))
    );
}

#[test]
fn a_command_wake_keeps_evidence_but_loses_replay_ownership_on_exit() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("s");
    mapper.begin_turn(&turn_input(1, &thread, "run", "full-access"), "default");
    launch(&mut mapper, "bg", Some("toolu-bg"), "Run tests");
    launch(&mut mapper, "later", Some("toolu-later"), "Run more tests");
    roster_now(&mut mapper, &thread, "later");
    roster_now(&mut mapper, &thread, "bg");
    mapper.handle(Inbound::from_value(final_result("waiting")));
    mapper.handle(Inbound::from_value(finished(
        "bg",
        Some("toolu-bg"),
        "failed",
    )));
    let wakes = wake_turn(&mut mapper);
    let generation = wakes[0]["delivery"]["live_replay"]["generation"]
        .as_str()
        .unwrap();
    assert!(mapper.owns_wake(generation));
    let more = mapper.handle(Inbound::from_value(reply_text("next", " More output.")));
    assert!(more.iter().any(
        |o| matches!(o, Out::Event(ProviderEvent::ContinuationUpdated {
        generation: g, output, ..
    }) if g == generation && output == "Back to it. More output.")
    ));
    let late = mapper.handle(Inbound::from_value(finished(
        "later",
        Some("toolu-later"),
        "completed",
    )));
    assert!(late.iter().any(|o| matches!(o, Out::Event(ProviderEvent::ContinuationUpdated {
        generation: g, completions, ..
    }) if g == generation && completions.iter().any(|c| c.task_id == "later" && c.outcome == "completed"))));
    mapper.on_exit(false, "lost CLI");
    mapper.new_process(2);
    assert!(!mapper.owns_wake(generation));
    assert_eq!(wakes[0]["detail"], "bg failed");
    assert_eq!(wakes[0]["delivery"]["live_replay"]["output"], "Back to it.");
    assert_eq!(
        wakes[0]["delivery"]["live_replay"]["completions"],
        json!([{"taskId":"bg","outcome":"failed","output":"bg failed"}])
    );
    let next = wake_turn(&mut mapper);
    assert_ne!(next[0]["delivery"]["live_replay"]["generation"], generation);
    assert!(!mapper.owns_wake(generation));
}

#[test]
fn idle_process_exit_clears_awaited_commands_and_owed_wakes() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("s");
    mapper.begin_turn(&turn_input(1, &thread, "run", "full-access"), "default");
    launch(&mut mapper, "bg", Some("toolu-bg"), "Run tests");
    roster_now(&mut mapper, &thread, "bg");
    mapper.handle(Inbound::from_value(final_result("waiting")));
    assert!(!mapper.turn_active());
    assert!(mapper.has_pending_background_work());
    let outs = mapper.on_exit(false, "lost CLI");
    assert_eq!(last_roster(&outs), Some(json!([])));
    assert!(!mapper.has_pending_background_work());
    assert!(mapper.on_exit(true, "closed").is_empty());
}

/// An awaited command that finishes while Claude writes its final reply stays listed with its
/// wait mark and launch identity until its wake takes it in. A second awaited command, still
/// running, and an unawaited one keep their own state.
#[test]
fn an_awaited_command_finishing_during_the_final_reply_keeps_its_identity() {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("held-await");
    let thread_json = serde_json::to_value(&thread).unwrap();
    m.begin_turn(
        &turn_input(1, &thread, "run the checks", "full-access"),
        "default",
    );
    launch(&mut m, "bg-tests", Some("toolu-tests"), "Run tests");
    launch(&mut m, "bg-lint", Some("toolu-lint"), "Run lint");
    launch(&mut m, "bg-serve", Some("toolu-serve"), "Serve docs");
    let tests = awaited(launched("bg-tests", "toolu-tests", "Run tests"));
    let lint = awaited(launched("bg-lint", "toolu-lint", "Run lint"));
    let serve = launched("bg-serve", "toolu-serve", "Serve docs");

    let (matched, outs) =
        m.await_background_tasks(&thread_json, &["bg-tests".into(), "bg-lint".into()], true);
    assert_eq!(matched, vec!["bg-tests".to_string(), "bg-lint".to_string()]);
    assert_eq!(
        last_roster(&outs),
        Some(json!([tests, lint, serve])),
        "after the explicit wait"
    );

    // The final reply has started; the awaited test run finishes under it.
    m.handle(Inbound::from_value(reply_text(
        "final",
        "Checks are running.",
    )));
    let outs = m.handle(Inbound::from_value(finished(
        "bg-tests",
        Some("toolu-tests"),
        "completed",
    )));
    let roster = last_roster(&outs).expect("the finish publishes the roster");
    assert_eq!(
        task(&roster, "bg-tests"),
        Some(&tests),
        "held after notification"
    );
    assert_eq!(task(&roster, "bg-lint"), Some(&lint));
    assert_eq!(task(&roster, "bg-serve"), Some(&serve));
    assert_eq!(roster.as_array().map(Vec::len), Some(3));

    // A duplicate notification with another outcome changes nothing.
    let outs = m.handle(Inbound::from_value(finished(
        "bg-tests",
        Some("toolu-tests"),
        "failed",
    )));
    assert_eq!(last_roster(&outs), None);

    let outs = m.handle(Inbound::from_value(final_result("Checks are running.")));
    let roster = last_roster(&outs).expect("the result publishes the roster");
    assert_eq!(
        task(&roster, "bg-tests"),
        Some(&tests),
        "held after the final result"
    );
    assert_eq!(task(&roster, "bg-lint"), Some(&lint));
    assert_eq!(task(&roster, "bg-serve"), Some(&serve));
    assert!(m.has_pending_background_work());

    // One wake, with the original outcome.
    let wakes = wake_turn(&mut m);
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert_eq!(
        wakes[0]["notification"],
        json!({"outcome": "completed", "source": {"kind": "command"},
            "summary": "Command \"Run tests\" finished"})
    );
    m.begin_continuation(
        &turn_input(2, &thread, "continue", "full-access"),
        "default",
    );
    let roster = roster_now(&mut m, &thread_json, "bg-lint");
    assert_eq!(
        roster,
        json!([lint, serve]),
        "the held entry and its mark leave together"
    );
}

/// Unawaited and explicitly unmarked commands that finish during the final reply are held
/// unmarked, with only the identity they had. A task with no launch tool call gets none.
/// Failed and stopped results keep their outcomes.
#[test]
fn unmarked_commands_finishing_during_the_final_reply_stay_unmarked() {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("held-plain");
    let thread_json = serde_json::to_value(&thread).unwrap();
    m.begin_turn(&turn_input(1, &thread, "build", "full-access"), "default");
    launch(&mut m, "bg-build", None, "Build");
    launch(&mut m, "bg-watch", Some("toolu-watch"), "Watch");
    launch(&mut m, "bg-keep", Some("toolu-keep"), "Keep");
    let (matched, _) = m.await_background_tasks(&thread_json, &["bg-watch".into()], true);
    assert_eq!(matched, vec!["bg-watch".to_string()]);
    let (matched, outs) = m.await_background_tasks(&thread_json, &["bg-watch".into()], false);
    assert_eq!(matched, vec!["bg-watch".to_string()]);
    let build = json!({"taskId": "bg-build", "kind": "command", "description": "Build"});
    let watch = launched("bg-watch", "toolu-watch", "Watch");
    let keep = launched("bg-keep", "toolu-keep", "Keep");
    assert_eq!(last_roster(&outs), Some(json!([build, watch, keep])));

    m.handle(Inbound::from_value(reply_text("final", "Started.")));
    m.handle(Inbound::from_value(finished("bg-build", None, "failed")));
    m.handle(Inbound::from_value(finished(
        "bg-watch",
        Some("toolu-watch"),
        "stopped",
    )));
    let outs = m.handle(Inbound::from_value(final_result("Started.")));
    assert_eq!(last_roster(&outs), Some(json!([keep, build, watch])));

    let wakes = wake_turn(&mut m);
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    // The existing notice folds a failure and a stop into one failed notice.
    assert_eq!(
        wakes[0]["notification"],
        json!({"outcome": "failed", "source": {"kind": "command"},
            "summary": "Command \"Build\" and command \"Watch\" failed"})
    );
    m.begin_continuation(
        &turn_input(2, &thread, "continue", "full-access"),
        "default",
    );
    let (_, outs) = m.await_background_tasks(&thread_json, &["bg-keep".into()], false);
    assert_eq!(last_roster(&outs), Some(json!([keep])));
}

/// An awaited command that finishes with no turn running is owed to its wake with its mark,
/// and leaves with the continuation.
#[test]
fn an_awaited_command_finishing_while_idle_keeps_its_identity_until_its_wake() {
    let mut m = Mapper::new(FixedEnv::default(), SESSION);
    let thread = provider_thread("idle-await");
    let thread_json = serde_json::to_value(&thread).unwrap();
    m.begin_turn(&turn_input(1, &thread, "run", "full-access"), "default");
    launch(&mut m, "bg-tests", Some("toolu-tests"), "Run tests");
    launch(&mut m, "bg-lint", Some("toolu-lint"), "Run lint");
    m.await_background_tasks(&thread_json, &["bg-tests".into(), "bg-lint".into()], true);
    m.handle(Inbound::from_value(reply_text("final", "Waiting.")));
    m.handle(Inbound::from_value(final_result("Waiting.")));
    let tests = awaited(launched("bg-tests", "toolu-tests", "Run tests"));
    let lint = awaited(launched("bg-lint", "toolu-lint", "Run lint"));

    let outs = m.handle(Inbound::from_value(finished(
        "bg-tests",
        Some("toolu-tests"),
        "completed",
    )));
    assert_eq!(last_roster(&outs), Some(json!([lint, tests])));
    let outs = m.handle(Inbound::from_value(finished(
        "bg-tests",
        Some("toolu-tests"),
        "failed",
    )));
    assert_eq!(last_roster(&outs), None, "a duplicate changes nothing");

    let wakes = wake_turn(&mut m);
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert_eq!(wakes[0]["notification"]["outcome"], "completed");
    m.begin_continuation(
        &turn_input(2, &thread, "continue", "full-access"),
        "default",
    );
    assert_eq!(roster_now(&mut m, &thread_json, "bg-lint"), json!([lint]));
}

#[test]
fn task_review_boundary_actual_tool_requests_on_git_checkout() {
    let dir = std::env::temp_dir().join(conn_support::uuid_v4());
    std::fs::create_dir(&dir).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    };
    git(&["init", "-q"]);
    std::fs::write(dir.join("work"), "candidate").unwrap();
    git(&["add", "work"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.org",
        "commit",
        "-qm",
        "candidate",
    ]);
    let head = git(&["rev-parse", "HEAD"]);
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let mut turn = turn_input(1, &provider_thread("review"), "review", "approval-required");
    turn.thread_id = "mcp:review:first".into();
    turn.runtime_policy
        .bind_task_review(turn.thread_id.as_str());
    mapper.begin_turn(&turn, "dontAsk");
    mapper.set_policy_asks(false);
    for (name, input, expected) in [
        ("Read", json!({"file_path":dir.join("work")}), "allow"),
        (
            "Write",
            json!({"file_path":dir.join("new"),"content":"create"}),
            "deny",
        ),
        (
            "Edit",
            json!({"file_path":dir.join("work"),"old_string":"candidate","new_string":"changed"}),
            "deny",
        ),
        ("Bash", json!({"command":"rm work"}), "deny"),
        ("Bash", json!({"command":"git reset --hard HEAD~1"}), "deny"),
        ("Agent", json!({"prompt":"edit work"}), "deny"),
        ("mcp__conn__delegate_task", json!({}), "deny"),
        ("mcp__conn__orbit_review_receipt", json!({}), "allow"),
        (
            "mcp__conn__orbit_review_read",
            json!({"view":"file","path":"work"}),
            "allow",
        ),
    ] {
        let outs=mapper.handle(Inbound::from_value(json!({"type":"control_request","request_id":"request","request":{"subtype":"can_use_tool","tool_name":name,"input":input,"tool_use_id":"tool"}})));
        let Some(Out::Write(reply)) = outs.last() else {
            panic!("missing reply for {name}")
        };
        let reply: Value = serde_json::from_str(reply).unwrap();
        assert_eq!(
            reply["response"]["response"]["behavior"], expected,
            "{name}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("work")).unwrap(),
        "candidate"
    );
    assert_eq!(head, git(&["rev-parse", "HEAD"]));
    assert!(git(&["status", "--porcelain"]).is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

/// The `turnTokenUsage` rows `frame` makes, with their turn's model and status.
fn turn_usage_rows(mapper: &mut Mapper<FixedEnv>, frame: Value) -> Vec<Value> {
    mapper
        .handle(Inbound::from_value(frame))
        .into_iter()
        .filter_map(|out| match out {
            Out::Event(ProviderEvent::ProviderTurnUpdated { provider_turn, .. }) => {
                Some(to_json(&provider_turn))
            }
            _ => None,
        })
        .collect()
}

/// A running turn shows the tokens of its API calls so far, each `message.id` once, however often
/// its counts are repeated. The result's usage replaces them.
#[test]
fn a_running_turn_counts_each_api_call_once() {
    let mut mapper = Mapper::new(FixedEnv::default(), SESSION);
    let started = mapper.begin_turn(
        &turn_input(1, &provider_thread("live"), "test", "full-access"),
        "default",
    );
    assert!(started.iter().all(|out| !matches!(out,
        Out::Event(ProviderEvent::ProviderTurnUpdated { provider_turn, .. })
            if to_json(provider_turn).get("turnTokenUsage").is_some())));

    let start = |id: &str, usage: Value| {
        json!({"type": "stream_event", "parent_tool_use_id": null, "event": {
            "type": "message_start",
            "message": {"id": id, "model": "claude-opus-5-5", "usage": usage}}})
    };
    let delta = |usage: Value| {
        json!({"type": "stream_event", "parent_tool_use_id": null, "event": {
            "type": "message_delta", "delta": {}, "usage": usage}})
    };
    let whole = |id: &str, parent: Value, usage: Value| {
        json!({"type": "assistant", "uuid": format!("u-{id}"), "parent_tool_use_id": parent,
            "message": {"id": id, "model": "claude-opus-5-5", "content": [], "usage": usage}})
    };
    let first = json!({"input_tokens": 10, "cache_creation_input_tokens": 20,
        "cache_read_input_tokens": 70, "output_tokens": 1});
    // Input, cached input, cache creation and output of the latest row, which must be partial.
    let counts = |rows: &[Value]| {
        let row = rows.last().expect("a running row");
        let usage = &row["turnTokenUsage"];
        assert_eq!(row["status"], "running");
        assert_eq!(usage["usageStatus"], "partial", "{row}");
        assert_eq!(usage["usageScope"], "main_agent");
        assert_eq!(usage["models"], json!(["claude-opus-5-5"]));
        [
            "inputTokens",
            "cachedInputTokens",
            "cacheCreationTokens",
            "outputTokens",
        ]
        .map(|key| usage[key].as_u64().unwrap())
    };

    // No counters yet, no usage row.
    let empty = turn_usage_rows(&mut mapper, start("m0", json!({})));
    assert!(empty.iter().all(|row| row.get("turnTokenUsage").is_none()));

    let rows = turn_usage_rows(&mut mapper, start("m1", first.clone()));
    assert_eq!(counts(&rows), [100, 70, 20, 1]);
    // The same call's whole frames, one per content block, repeat its first counts.
    for _ in 0..2 {
        let _ = turn_usage_rows(&mut mapper, whole("m1", Value::Null, first.clone()));
    }
    // A delta holds the message's totals so far, not increments.
    for output in [30, 45, 45] {
        let rows = turn_usage_rows(
            &mut mapper,
            delta(json!({"output_tokens": output,
                "output_tokens_details": {"thinking_tokens": 12}})),
        );
        assert_eq!(counts(&rows), [100, 70, 20, output]);
        assert_eq!(rows[0]["turnTokenUsage"]["reasoningTokens"], 12);
    }

    // The second call adds to the first. A late frame of the first and a subagent's call do not.
    let second = json!({"input_tokens": 5, "cache_read_input_tokens": 95, "output_tokens": 2});
    let rows = turn_usage_rows(&mut mapper, start("m2", second));
    assert_eq!(counts(&rows), [200, 165, 20, 47]);
    let _ = turn_usage_rows(
        &mut mapper,
        whole(
            "sub",
            json!("tool"),
            json!({"input_tokens": 900, "output_tokens": 900}),
        ),
    );
    let rows = turn_usage_rows(&mut mapper, delta(json!({"output_tokens": 8})));
    assert_eq!(counts(&rows), [200, 165, 20, 53]);
    let _ = turn_usage_rows(&mut mapper, whole("m1", Value::Null, first));

    // A call that was not streamed counts from its whole frame, once.
    let third = json!({"input_tokens": 50, "output_tokens": 4});
    let rows = turn_usage_rows(&mut mapper, whole("m3", Value::Null, third.clone()));
    assert_eq!(counts(&rows), [250, 165, 20, 57]);
    let _ = turn_usage_rows(&mut mapper, whole("m3", Value::Null, third));

    // Compaction resets the context size, not what the turn used.
    let rows = turn_usage_rows(
        &mut mapper,
        json!({"type": "system", "subtype": "compact_boundary", "uuid": "b",
            "compact_metadata": {"trigger": "auto", "pre_tokens": 300, "post_tokens": 10}}),
    );
    assert_eq!(rows.last().unwrap()["tokenUsage"]["usedTokens"], 10);
    assert_eq!(counts(&rows), [250, 165, 20, 57]);

    // The result is the authority, also where it differs.
    let rows = turn_usage_rows(
        &mut mapper,
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "ok",
            "terminal_reason": "completed", "num_turns": 1, "total_cost_usd": 0,
            "duration_ms": 1, "duration_api_ms": 1,
            "usage": {"input_tokens": 60, "cache_creation_input_tokens": 20,
                "cache_read_input_tokens": 165, "output_tokens": 60},
            "modelUsage": {}}),
    );
    let last = rows.last().unwrap();
    assert_eq!(last["status"], "completed");
    assert_eq!(
        last["turnTokenUsage"],
        json!({"usageScope": "main_agent", "hasSubagents": false, "usageStatus": "complete",
            "models": ["claude-opus-5-5"], "inputTokens": 245, "cachedInputTokens": 165,
            "cacheCreationTokens": 20, "outputTokens": 60})
    );
}
