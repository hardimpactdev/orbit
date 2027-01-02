//! `/goal` through a scripted app-server: the native `thread/goal/*` operations upstream's
//! `CodexAdapterV2` sends (`runGoalCommand`, `activateGoal`, the goal hold), compared on the
//! wire and in the events. Ports the "native goals" cases of `CodexAdapterV2.test.ts`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use conn_contract::{ProviderThread, from_json, to_json};
use conn_provider::{
    AbandonTurnStartInput, EnsureThreadInput, GoalStopCheck, InterruptInput, OpenSessionInput,
    OpenedSession, Provider, ProviderEvent, Session,
};
use conn_provider_support::ids;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::session::tests::{policy, turn};
use crate::{CodexConfig, CodexProvider, mapper::DRIVER};

const OBJECTIVE: &str = "Ship the feature";

fn goal(status: &str, tokens: u64) -> String {
    json!({"threadId": "th1", "objective": OBJECTIVE, "status": status, "tokenBudget": null,
        "tokensUsed": tokens, "timeUsedSeconds": 3, "createdAt": 1_782_622_440,
        "updatedAt": 1_782_622_450})
    .to_string()
}

/// The app-server: `thread/goal/get` answers `current`; setting a goal active runs `on_active`
/// (the frames Codex sends once the goal drives the thread).
fn script(current: &str, on_active: &[String]) -> String {
    script_with(current, on_active, "")
}

/// [`script`] with `cases` (shell `case` arms) matched first.
fn script_with(current: &str, on_active: &[String], cases: &str) -> String {
    let emits: String = on_active
        .iter()
        .map(|frame| format!("      emit '{frame}'\n"))
        .collect();
    let paused = goal("paused", 0);
    let active = goal("active", 0);
    format!(
        r#"#!/bin/sh
emit() {{ printf '%s\n' "$1"; }}
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.stdin"
  id=$(printf '%s' "$line" | sed -n 's/^{{"id":\([0-9]*\).*/\1/p')
  case "$line" in
{cases}
    *'"method":"initialize"'*) emit "{{\"id\":$id,\"result\":{{\"userAgent\":\"Conn/0.167.0 (x)\"}}}}" ;;
    *'"method":"thread/name/set"'*) emit "{{\"id\":$id,\"result\":{{}}}}" ;;
    *'"method":"model/list"'*) emit "{{\"id\":$id,\"result\":{{\"data\":[],\"nextCursor\":null}}}}" ;;
    *'"method":"thread/start"'*) emit "{{\"id\":$id,\"result\":{{\"thread\":{{\"id\":\"th1\",\"createdAt\":1,\"updatedAt\":2}}}}}}" ;;
    *'"method":"config/read"'*) emit "{{\"id\":$id,\"result\":{{\"config\":{{}}}}}}" ;;
    *'"method":"thread/goal/get"'*) emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{current}')}}}}" ;;
    *'"method":"thread/goal/clear"'*)
      emit "{{\"id\":$id,\"result\":{{\"cleared\":true}}}}"
      emit '{{"method":"thread/goal/cleared","params":{{"threadId":"th1"}}}}' ;;
    *'"method":"thread/goal/set"'*'"status":"active"'*)
      emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{active}')}}}}"
{emits}      ;;
    *'"method":"thread/goal/set"'*) emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{paused}')}}}}" ;;
    *'"method":"turn/start"'*'goal is already set'*)
      emit "{{\"id\":$id,\"result\":{{\"turn\":{{\"id\":\"g1\",\"startedAt\":null}}}}}}" ;;
    *'"method":"turn/start"'*)
      emit "{{\"id\":$id,\"result\":{{\"turn\":{{\"id\":\"tu0\",\"startedAt\":null}}}}}}"
      emit '{{"method":"turn/completed","params":{{"threadId":"th1","turn":{{"id":"tu0","status":"completed","completedAt":3}}}}}}' ;;
    *'"method":"turn/interrupt"'*)
      emit "{{\"id\":$id,\"result\":{{}}}}"
      turn=$(printf '%s' "$line" | sed -n 's/.*"turnId":"\([^"]*\)".*/\1/p')
      emit "{{\"method\":\"turn/completed\",\"params\":{{\"threadId\":\"th1\",\"turn\":{{\"id\":\"$turn\",\"status\":\"interrupted\",\"completedAt\":4}}}}}}" ;;
    *'"method":"thread/backgroundTerminals/terminate"'*) emit "{{\"id\":$id,\"result\":{{}}}}" ;;
    *'"method":"thread/unsubscribe"'*) emit "{{\"id\":$id,\"result\":{{}}}}" ;;
  esac
done
"#
    )
}

struct Fixture {
    dir: PathBuf,
    provider: CodexProvider,
    session: Box<dyn Session>,
    events: mpsc::Receiver<ProviderEvent>,
    thread: ProviderThread,
}

impl Fixture {
    async fn open(name: &str, script: &str, grace: Duration) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "conn-codex-goal-{name}-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("codex");
        conn_support::test_util::executable(&binary, script).unwrap();
        let provider = CodexProvider::new(
            "codex".into(),
            CodexConfig {
                binary,
                home_path: Some(dir.clone()),
                attachments_dir: Some(dir.clone()),
                goal_continuation_grace: grace,
                stop_confirm_timeout: Duration::from_secs(2),
                call_setup_timeout: Duration::from_secs(3),
                call_stop_timeout: Duration::from_secs(2),
                call_tail_timeout: Duration::from_secs(1),
                ..CodexConfig::default()
            },
        );
        let OpenedSession {
            session, events, ..
        } = open_session(&provider, "s1").await;
        let thread = session
            .ensure_thread(EnsureThreadInput {
                thread_id: "t1".into(),
                title: None,
                model_selection: selection(),
                runtime_policy: policy(),
                existing_provider_thread: None,
            })
            .await
            .unwrap();
        Self {
            dir,
            provider,
            session,
            events,
            thread,
        }
    }

    /// A second session on the same app-server, which keeps the process shared.
    async fn second_session(&self) -> Box<dyn Session> {
        open_session(&self.provider, "s2").await.session
    }

    /// Events until the run's terminal, within 10 s.
    async fn until_terminal(&mut self) -> Vec<Value> {
        tokio::time::timeout(
            Duration::from_secs(10),
            crate::session::tests::until(&mut self.events, "turn.terminal"),
        )
        .await
        .expect("the run ended within 10 s")
    }

    /// The `thread/goal/*` and `turn/*` requests the session wrote, in order.
    fn requests(&self) -> Vec<Value> {
        wire(&self.dir.join("codex.stdin"))
    }

    async fn finish(self) {
        self.session.close().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn selection() -> conn_contract::ModelSelection {
    from_json(json!({"instanceId": "codex", "model": "gpt-6-luna"})).unwrap()
}

async fn open_session(provider: &CodexProvider, id: &str) -> OpenedSession {
    provider
        .open_session(OpenSessionInput {
            thread_id: "t1".into(),
            provider_session_id: id.into(),
            model_selection: selection(),
            runtime_policy: policy(),
            resume_from_session: None,
            mcp_servers: vec![],
            host: None,
        })
        .await
        .unwrap()
}

fn wire(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|frame| {
            frame["method"].as_str().is_some_and(|m| {
                m.starts_with("thread/goal/")
                    || m.starts_with("turn/")
                    || m.starts_with("thread/backgroundTerminals/")
                    || m == "thread/unsubscribe"
            })
        })
        .collect()
}

fn methods(frames: &[Value]) -> Vec<&str> {
    frames
        .iter()
        .filter_map(|frame| frame["method"].as_str())
        .collect()
}

fn terminals(events: &[Value]) -> Vec<(String, String)> {
    events
        .iter()
        .filter(|e| e["type"] == "turn.terminal")
        .map(|e| {
            (
                e["providerTurnId"].as_str().unwrap_or_default().to_owned(),
                e["status"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn goal_statuses(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|e| e["type"] == "provider_thread.updated")
        .map(|e| e["providerThread"]["goal"]["status"].clone())
        .collect()
}

fn turn_statuses(events: &[Value], provider_turn: &str) -> Vec<String> {
    events
        .iter()
        .filter(|e| {
            e["type"] == "provider_turn.updated" && e["providerTurn"]["id"] == provider_turn
        })
        .map(|e| {
            e["providerTurn"]["status"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

fn updated(status: &str, tokens: u64, turn: &str) -> String {
    format!(
        r#"{{"method":"thread/goal/updated","params":{{"threadId":"th1","turnId":{turn},"goal":{}}}}}"#,
        goal(status, tokens)
    )
}

/// A background terminal (`processId` 9) the goal turn `turn` starts and leaves running.
fn background_command(turn: &str) -> String {
    format!(
        r#"{{"method":"item/started","params":{{"threadId":"th1","turnId":"{turn}","item":{{"type":"commandExecution","id":"c9","command":"npm run dev","processId":"9","status":"inProgress"}}}}}}"#
    )
}

/// The `thread/backgroundTerminals/terminate` requests, as their process ids.
fn terminated(frames: &[Value]) -> Vec<Value> {
    frames
        .iter()
        .filter(|f| f["method"] == "thread/backgroundTerminals/terminate")
        .map(|f| f["params"]["processId"].clone())
        .collect()
}

fn turn_frame(method: &str, id: &str, status: &str) -> String {
    format!(
        r#"{{"method":"{method}","params":{{"threadId":"th1","turn":{{"id":"{id}","status":"{status}","startedAt":null,"completedAt":3}}}}}}"#
    )
}

/// `keeps a /goal run open across the turns Codex continues on its own`: the objective is set
/// paused, the first turn starts with upstream's prompt, then the goal goes active. Codex's own
/// continuation joins the same run, and only its end settles the run.
#[tokio::test(flavor = "current_thread")]
async fn a_goal_run_stays_open_across_codexs_continuation() {
    let script = script(
        "null",
        &[
            updated("active", 0, "\"g1\""),
            turn_frame("turn/completed", "g1", "completed"),
            turn_frame("turn/started", "g2", "inProgress"),
            updated("complete", 1200, "\"g2\""),
            turn_frame("turn/completed", "g2", "completed"),
        ],
    );
    let mut fixture = Fixture::open("continue", &script, Duration::from_secs(5)).await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, &format!("/goal {OBJECTIVE}")))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;

    let requests = fixture.requests();
    assert_eq!(
        methods(&requests),
        [
            "thread/goal/get",
            "thread/goal/set",
            "turn/start",
            "thread/goal/set"
        ]
    );
    assert_eq!(
        requests[1]["params"],
        json!({"threadId": "th1", "objective": OBJECTIVE, "status": "paused"})
    );
    assert_eq!(
        requests[2]["params"]["input"][0]["text"],
        format!(
            "This thread's goal is already set. Do not call create_goal. Start working on it now: {OBJECTIVE}"
        )
    );
    assert_eq!(
        requests[3]["params"],
        json!({"threadId": "th1", "status": "active"})
    );
    let g1 = ids::provider_turn_id(DRIVER, "g1");
    let g2 = ids::provider_turn_id(DRIVER, "g2");
    assert_eq!(terminals(&events), [(g2.clone(), "completed".to_owned())]);
    let running: Vec<(Value, Value, Value)> = events
        .iter()
        .filter(|e| {
            e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "running"
        })
        .map(|e| {
            let t = &e["providerTurn"];
            (
                t["id"].clone(),
                t["runAttemptId"].clone(),
                t["ordinal"].clone(),
            )
        })
        .collect();
    assert_eq!(
        running,
        [
            (json!(g1), json!("a1"), json!(1)),
            (json!(g2), json!("a1"), json!(2))
        ]
    );
    assert_eq!(turn_statuses(&events, &g1), ["running", "completed"]);
    // Set paused until its first turn starts: only the result shows.
    let goals = goal_statuses(&events);
    assert!(!goals.contains(&json!("paused")), "{goals:?}");
    assert_eq!(goals.last(), Some(&json!("complete")));
    fixture.finish().await;
}

/// `seventh audit clears a native goal without starting a model turn`.
#[tokio::test(flavor = "current_thread")]
async fn clear_removes_a_paused_goal_without_a_model_turn() {
    let script = script(&goal("paused", 7), &[]);
    let mut fixture = Fixture::open("clear", &script, Duration::from_secs(5)).await;
    let mut thread = to_json(&fixture.thread);
    thread["goal"] = json!({"objective": OBJECTIVE, "status": "paused", "tokensUsed": 7,
        "tokenBudget": null, "timeUsedSeconds": 3});
    let thread: ProviderThread = from_json(thread).unwrap();
    fixture
        .session
        .start_turn(turn(&thread, 1, "/goal clear"))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;

    assert_eq!(
        methods(&fixture.requests()),
        ["thread/goal/get", "thread/goal/clear"]
    );
    let command_turn = events
        .iter()
        .find(|e| e["type"] == "provider_turn.updated")
        .unwrap();
    assert_eq!(command_turn["providerTurn"]["nativeTurnRef"], Value::Null);
    assert_eq!(terminals(&events).len(), 1);
    assert_eq!(terminals(&events)[0].1, "completed");
    assert_eq!(goal_statuses(&events).last(), Some(&Value::Null));
    assert!(
        !events.iter().any(|e| e["type"] == "message.updated"),
        "a cleared goal replies through the goal row"
    );
    fixture.finish().await;
}

/// Plain chat still starts one ordinary turn with its own text.
#[tokio::test(flavor = "current_thread")]
async fn plain_chat_starts_one_ordinary_turn() {
    let mut fixture = Fixture::open("plain", &script("null", &[]), Duration::from_secs(5)).await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, "plain request"))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    let requests = fixture.requests();
    assert_eq!(methods(&requests), ["turn/start"]);
    assert_eq!(requests[0]["params"]["input"][0]["text"], "plain request");
    assert_eq!(terminals(&events).len(), 1);
    fixture.finish().await;
}

/// `rejects an oversized /goal objective before any goal request`.
#[tokio::test(flavor = "current_thread")]
async fn an_oversized_objective_fails_before_any_goal_request() {
    let fixture = Fixture::open("oversized", &script("null", &[]), Duration::from_secs(5)).await;
    let error = fixture
        .session
        .start_turn(turn(
            &fixture.thread,
            1,
            &format!("/goal {}", "x".repeat(4001)),
        ))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("4001") && error.contains("4000"), "{error}");
    assert!(fixture.requests().is_empty());
    fixture.finish().await;
}

/// `pauses a goal Codex does not continue before its run settles`.
#[tokio::test(flavor = "current_thread")]
async fn a_goal_codex_does_not_continue_is_paused_before_the_run_settles() {
    let script = script(
        "null",
        &[
            updated("active", 10, "\"g1\""),
            turn_frame("turn/completed", "g1", "completed"),
            updated("active", 11, "null"),
        ],
    );
    let mut fixture = Fixture::open("expire", &script, Duration::from_millis(300)).await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, &format!("/goal {OBJECTIVE}")))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    let requests = fixture.requests();
    assert_eq!(
        requests.last().unwrap()["params"],
        json!({"threadId": "th1", "status": "paused"})
    );
    assert_eq!(terminals(&events)[0].1, "completed");
    assert_eq!(goal_statuses(&events).last(), Some(&json!("paused")));
    fixture.finish().await;
}

/// `settles a run held for the next goal turn when Stop arrives in between`: no
/// `turn/interrupt`, the held turn completes and the run ends interrupted. The held turn is
/// still an interruption root: its background terminal is stopped.
#[tokio::test(flavor = "current_thread")]
async fn stop_between_goal_turns_settles_the_held_run() {
    let script = script(
        "null",
        &[
            updated("active", 10, "\"g1\""),
            background_command("g1"),
            turn_frame("turn/completed", "g1", "completed"),
            updated("active", 11, "null"),
        ],
    );
    let mut fixture = Fixture::open("stop", &script, Duration::from_secs(30)).await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, &format!("/goal {OBJECTIVE}")))
        .await
        .unwrap();
    let g1 = ids::provider_turn_id(DRIVER, "g1");
    // The goal update after the turn ended shows; the held turn shows no end yet.
    let mut seen = Vec::new();
    while !seen.iter().any(|e: &Value| {
        e["type"] == "provider_thread.updated" && e["providerThread"]["goal"]["tokensUsed"] == 11
    }) {
        let event = tokio::time::timeout(Duration::from_secs(10), fixture.events.recv())
            .await
            .expect("the goal update within 10 s")
            .expect("events");
        seen.push(serde_json::to_value(event).unwrap());
    }
    assert_eq!(turn_statuses(&seen, &g1), ["running"]);
    assert!(terminals(&seen).is_empty());
    fixture
        .session
        .interrupt_turn(InterruptInput {
            provider_thread: fixture.thread.clone(),
            provider_turn_id: g1.as_str().into(),
        })
        .await
        .unwrap();
    seen.extend(fixture.until_terminal().await);
    let requests = fixture.requests();
    assert!(!methods(&requests).contains(&"turn/interrupt"));
    assert_eq!(terminated(&requests), [json!("9")]);
    assert_eq!(turn_statuses(&seen, &g1), ["running", "completed"]);
    assert_eq!(terminals(&seen), [(g1, "interrupted".to_owned())]);
    fixture.finish().await;
}

/// `CodexAdapterV2.interruptTurn` keeps a goal run's earlier turns as lineage roots: a Stop
/// during the turn Codex continued with also stops what the first turn left running.
#[tokio::test(flavor = "current_thread")]
async fn stop_during_a_continued_goal_turn_stops_the_earlier_turns_work() {
    stop_continued_goal_turn("stop-continued", "", "interrupted").await;
}

/// `resolveGoalStopTarget` takes the lineage before it awaits the pause: a continued turn that
/// ends while Stop waits for the pause answer still has the first turn's work stopped.
#[tokio::test(flavor = "current_thread")]
async fn a_turn_that_ends_during_the_stops_pause_keeps_its_lineage() {
    let paused = goal("paused", 12);
    let cases = format!(
        r#"    *'"method":"thread/goal/set"'*'"objective"'*) emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{paused}')}}}}" ;;
    *'"method":"thread/goal/set"'*'"status":"paused"'*)
      emit '{update}'
      emit '{completed}'
      emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{paused}')}}}}" ;;
"#,
        update = updated("paused", 12, "\"g2\""),
        completed = turn_frame("turn/completed", "g2", "completed"),
    );
    // Codex completed `g2` itself, so Stop has no turn left to interrupt.
    stop_continued_goal_turn("stop-during-pause", &cases, "completed").await;
}

/// Stops the goal run's continued turn `g2` while the goal is active; `g1` left process 9.
/// `g2` ends as `ended`.
async fn stop_continued_goal_turn(name: &str, cases: &str, ended: &str) {
    let script = script_with(
        "null",
        &[
            updated("active", 10, "\"g1\""),
            background_command("g1"),
            turn_frame("turn/completed", "g1", "completed"),
            turn_frame("turn/started", "g2", "inProgress"),
        ],
        cases,
    );
    let mut fixture = Fixture::open(name, &script, Duration::from_secs(30)).await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, &format!("/goal {OBJECTIVE}")))
        .await
        .unwrap();
    let g2 = ids::provider_turn_id(DRIVER, "g2");
    let mut seen = Vec::new();
    while turn_statuses(&seen, &g2).is_empty() {
        let event = tokio::time::timeout(Duration::from_secs(10), fixture.events.recv())
            .await
            .expect("the continued turn within 10 s")
            .expect("events");
        seen.push(serde_json::to_value(event).unwrap());
    }
    fixture
        .session
        .interrupt_turn(InterruptInput {
            provider_thread: fixture.thread.clone(),
            provider_turn_id: g2.as_str().into(),
        })
        .await
        .unwrap();
    seen.extend(fixture.until_terminal().await);
    let requests = fixture.requests();
    assert_eq!(
        methods(&requests).contains(&"turn/interrupt"),
        ended == "interrupted"
    );
    assert_eq!(terminated(&requests), [json!("9")]);
    assert_eq!(terminals(&seen), [(g2, ended.to_owned())]);
    fixture.finish().await;
}

/// Upstream interrupts an abandoned `startTurn` at its next wait: a `/goal clear` whose start Stop
/// abandoned while `thread/goal/get` was in flight sends nothing more.
#[tokio::test(flavor = "current_thread")]
async fn an_abandoned_goal_command_sends_nothing_more() {
    // `thread/goal/get` gets no answer; a goal notification tells the test it went out.
    let get = format!(
        "    *'\"method\":\"thread/goal/get\"'*) emit '{}' ;;",
        updated("paused", 5, "null")
    );
    let script = script_with(&goal("paused", 7), &[], &get);
    let mut fixture = Fixture::open("abandon", &script, Duration::from_secs(5)).await;
    let input = turn(&fixture.thread, 1, "/goal clear");
    let abandon = AbandonTurnStartInput {
        thread_id: input.thread_id.clone(),
        run_id: input.run_id.clone(),
    };
    let session = &fixture.session;
    let events = &mut fixture.events;
    let (started, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), session.start_turn(input)),
        async {
            while events.recv().await.is_some_and(|e| {
                serde_json::to_value(e).unwrap()["type"] != "provider_thread.updated"
            }) {}
            session.abandon_turn_start(abandon).await;
        }
    );
    let error = started
        .expect("the abandoned start ends at its wait")
        .unwrap_err()
        .to_string();
    assert!(error.contains("Stop ended the turn"), "{error}");
    assert_eq!(methods(&fixture.requests()), ["thread/goal/get"]);
    fixture.finish().await;
}

/// Close cancels the goal's grace timer: a grace that runs out while a shared app-server
/// unloads the thread pauses nothing for the closed session. The held run still settles:
/// its completed turn shows, then its terminal.
#[tokio::test(flavor = "current_thread")]
async fn close_cancels_the_goal_grace() {
    let unsubscribe =
        r#"    *'"method":"thread/unsubscribe"'*) sleep 1; emit "{\"id\":$id,\"result\":{}}" ;;"#;
    let script = script_with(
        "null",
        &[
            updated("active", 10, "\"g1\""),
            turn_frame("turn/completed", "g1", "completed"),
            updated("active", 11, "null"),
        ],
        unsubscribe,
    );
    let mut fixture = Fixture::open("close", &script, Duration::from_millis(200)).await;
    let witness = fixture.second_session().await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, &format!("/goal {OBJECTIVE}")))
        .await
        .unwrap();
    // The update after the turn ended: the run is held and its grace is running.
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), fixture.events.recv())
            .await
            .expect("the goal update within 10 s")
            .expect("events");
        let event = serde_json::to_value(event).unwrap();
        if event["type"] == "provider_thread.updated"
            && event["providerThread"]["goal"]["tokensUsed"] == 11
        {
            break;
        }
    }
    fixture.session.close().await;
    let events = fixture.until_terminal().await;
    let g1 = ids::provider_turn_id(DRIVER, "g1");
    assert_eq!(turn_statuses(&events, &g1), ["completed"]);
    assert_eq!(terminals(&events), [(g1, "completed".to_owned())]);
    // A request on the shared process: every earlier line has been read by then.
    witness
        .ensure_thread(EnsureThreadInput {
            thread_id: "t2".into(),
            title: None,
            model_selection: selection(),
            runtime_policy: policy(),
            existing_provider_thread: None,
        })
        .await
        .unwrap();
    let requests = fixture.requests();
    let methods = methods(&requests);
    let closing = methods
        .iter()
        .position(|m| *m == "thread/unsubscribe")
        .expect("the shared process unloads the thread");
    assert!(
        !methods[closing..].contains(&"thread/goal/set"),
        "{methods:?}"
    );
    witness.close().await;
    let _ = std::fs::remove_dir_all(&fixture.dir);
}

#[tokio::test]
async fn goal_resume_reactivates_a_blocked_goal() {
    let blocked = goal("blocked", 10);
    let active = goal("active", 10);
    let extra = format!(
        r#"    *'"method":"thread/goal/set"'*'"status":"active"'*) emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{active}')}}}}" ;;
    *'"method":"turn/start"'*)
      emit "{{\"id\":$id,\"result\":{{\"turn\":{{\"id\":\"resume-turn\"}}}}}}"
      emit '{{"method":"turn/started","params":{{"threadId":"th1","turn":{{"id":"resume-turn"}}}}}}'
      emit '{{"method":"turn/completed","params":{{"threadId":"th1","turn":{{"id":"resume-turn","status":"completed"}}}}}}' ;;"#
    );
    let mut fixture = Fixture::open(
        "goal-resume-blocked",
        &script_with(&blocked, &[], &extra),
        Duration::from_secs(1),
    )
    .await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, "/goal resume"))
        .await
        .unwrap();
    let _ = fixture.until_terminal().await;
    let requests = fixture.requests();
    assert!(
        requests
            .iter()
            .any(|r| r["method"] == "thread/goal/set" && r["params"]["status"] == "active"),
        "expected thread/goal/set active, got: {requests:?}"
    );
    fixture.finish().await;
}

#[tokio::test]
async fn does_not_reactivate_a_goal_blocked_while_its_first_turn_starts() {
    let paused = goal("paused", 0);
    let blocked = goal("blocked", 0);
    let active = goal("active", 0);
    let extra = format!(
        r#"    *'"method":"thread/goal/set"'*'"status":"paused"'*) emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{paused}')}}}}" ;;
    *'"method":"thread/goal/set"'*'"status":"active"'*) emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{active}')}}}}" ;;
    *'"method":"turn/start"'*)
      emit '{{"method":"thread/goal/updated","params":{{"threadId":"th1","turnId":"goal-turn-1","goal":{blocked}}}}}'
      emit "{{\"id\":$id,\"result\":{{\"turn\":{{\"id\":\"goal-turn-1\"}}}}}}"
      emit '{{"method":"turn/started","params":{{"threadId":"th1","turn":{{"id":"goal-turn-1"}}}}}}'
      emit '{{"method":"turn/completed","params":{{"threadId":"th1","turn":{{"id":"goal-turn-1","status":"completed"}}}}}}' ;;"#
    );
    let mut fixture = Fixture::open(
        "goal-blocked-during-start",
        &script_with("null", &[], &extra),
        Duration::from_secs(1),
    )
    .await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, "/goal Ship the fix"))
        .await
        .unwrap();
    let _ = fixture.until_terminal().await;
    let requests = fixture.requests();
    assert!(
        !requests
            .iter()
            .any(|r| r["method"] == "thread/goal/set" && r["params"]["status"] == "active"),
        "should not force active after blocked update during start: {requests:?}"
    );
    fixture.finish().await;
}

#[tokio::test]
async fn restart_continuation_keeps_active_goal_running_and_waits_for_orphan_turn() {
    let active = goal("active", 50);
    let extra = format!(
        r#"    *'"method":"thread/resume"'*)
      emit "{{\"id\":$id,\"result\":{{\"thread\":{{\"id\":\"th1\",\"updatedAt\":1}}}}}}"
      emit '{{"method":"thread/goal/updated","params":{{"threadId":"th1","goal":{active}}}}}'
      emit '{{"method":"turn/started","params":{{"threadId":"th1","turn":{{"id":"orphan-1","status":"inProgress"}}}}}}' ;;
    *'"method":"turn/interrupt"'*'"turnId":"orphan-1"'*)
      emit "{{\"id\":$id,\"result\":{{}}}}"
      sleep 0.05
      emit '{{"method":"turn/completed","params":{{"threadId":"th1","turn":{{"id":"orphan-1","status":"interrupted"}}}}}}' ;;
    *'"method":"turn/start"'*)
      emit "{{\"id\":$id,\"result\":{{\"turn\":{{\"id\":\"cont-1\"}}}}}}"
      emit '{{"method":"turn/started","params":{{"threadId":"th1","turn":{{"id":"cont-1"}}}}}}'
      emit '{{"method":"turn/completed","params":{{"threadId":"th1","turn":{{"id":"cont-1","status":"completed"}}}}}}' ;;"#
    );
    let mut fixture = Fixture::open(
        "goal-restart-continuation",
        &script_with(&active, &[], &extra),
        Duration::from_secs(1),
    )
    .await;
    let resumed = fixture
        .session
        .resume_restart_thread(
            conn_provider::ResumeThreadInput {
                provider_thread: fixture.thread.clone(),
                thread_id: Some("t1".into()),
                model_selection: None,
                runtime_policy: Some(policy()),
            },
            "r-cont-1".into(),
        )
        .await
        .unwrap();
    let mut input = turn(&resumed, 2, "");
    input.run_id = "r-cont-1".into();
    input.restart_continuation_of_run_id = Some("r-orig".into());
    fixture.session.start_turn(input).await.unwrap();
    let _ = fixture.until_terminal().await;
    let requests = fixture.requests();
    let all_frames: Vec<Value> = std::fs::read_to_string(fixture.dir.join("codex.stdin"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let resume_req = all_frames
        .iter()
        .find(|r| r["method"] == "thread/resume")
        .expect("thread/resume sent");
    assert_eq!(resume_req["params"]["sandbox"], "read-only");
    let start_idx = requests
        .iter()
        .position(|r| r["method"] == "turn/start")
        .expect("turn/start sent");
    assert!(
        !requests[..start_idx]
            .iter()
            .any(|r| r["method"] == "thread/goal/set" && r["params"]["status"] == "paused"),
        "restart continuation must not pause the active goal before turn/start: {requests:?}"
    );
    assert!(
        requests[..start_idx]
            .iter()
            .any(|r| r["method"] == "turn/interrupt" && r["params"]["turnId"] == "orphan-1"),
        "expected orphan turn interrupt before turn/start: {requests:?}"
    );
    let start_req = &requests[start_idx];
    let prompt_text = start_req["params"]["input"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        prompt_text.contains("This thread's goal was not paused or changed, and it is still active. Do not call create_goal. For context, the goal is: Ship the feature"),
        "expected restart goal context in turn/start input, got: {prompt_text:?}"
    );
    fixture.finish().await;
}

#[tokio::test]
async fn end_restart_load_and_retry_restart_load_manage_goal_pause() {
    let active = goal("active", 50);
    let paused = goal("paused", 50);
    let extra = format!(
        r#"    *'"method":"thread/resume"'*)
      emit "{{\"id\":$id,\"result\":{{\"thread\":{{\"id\":\"th1\",\"updatedAt\":1}}}}}}"
      emit '{{"method":"thread/goal/updated","params":{{"threadId":"th1","goal":{active}}}}}' ;;
    *'"method":"thread/goal/set"'*'"status":"paused"'*)
      emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{paused}')}}}}" ;;"#
    );
    let fixture = Fixture::open(
        "goal-end-and-retry-restart-load",
        &script_with(&active, &[], &extra),
        Duration::from_secs(1),
    )
    .await;
    let resumed = fixture
        .session
        .resume_restart_thread(
            conn_provider::ResumeThreadInput {
                provider_thread: fixture.thread.clone(),
                thread_id: Some("t1".into()),
                model_selection: None,
                runtime_policy: Some(policy()),
            },
            "r-cont-1".into(),
        )
        .await
        .unwrap();
    // Hand the load to the retry run.
    fixture
        .session
        .retry_restart_load(conn_provider::RetryRestartLoadInput {
            provider_thread: resumed.clone(),
            run_id: "r-cont-1".into(),
            retry_run_id: "r-cont-2".into(),
        })
        .await;
    // Ending the old run leaves the retry's load alone.
    fixture
        .session
        .end_restart_load(conn_provider::RestartLoadInput {
            provider_thread: resumed.clone(),
            run_id: "r-cont-1".into(),
        })
        .await;
    assert!(
        !fixture
            .requests()
            .iter()
            .any(|r| r["method"] == "thread/goal/set" && r["params"]["status"] == "paused"),
        "ending old run must not pause goal after retry took over"
    );
    // Ending the retry run pauses the active goal.
    fixture
        .session
        .end_restart_load(conn_provider::RestartLoadInput {
            provider_thread: resumed,
            run_id: "r-cont-2".into(),
        })
        .await;
    assert!(
        fixture
            .requests()
            .iter()
            .any(|r| r["method"] == "thread/goal/set" && r["params"]["status"] == "paused"),
        "ending active retry run must pause goal"
    );
    fixture.finish().await;
}

/// The app-server for a goal that delegates. The first activation ends the goal turn `g1`, and
/// Codex continues at once with `g2`. The wake turn `w1` starts on "Subagent completed"; the
/// next activation ends it and continues with `w2`, which completes the goal.
fn delegating_script(current: &str) -> String {
    failing_wake_script(current, 0, 0)
}

/// [`delegating_script`] where Codex rejects the first `gets` goal reads once the goal was
/// active, and the first `sets` activations of the wake turn, which goes on running.
fn failing_wake_script(current: &str, gets: usize, sets: usize) -> String {
    let frames = |frames: &[String]| -> String {
        frames
            .iter()
            .map(|frame| format!("        emit '{frame}'\n"))
            .collect()
    };
    // The goal turn outlives its activation, as a model turn does.
    let first = frames(&[
        updated("active", 10, "\"g1\""),
        turn_frame("turn/completed", "g1", "completed"),
        turn_frame("turn/started", "g2", "inProgress"),
    ]);
    let wake = frames(&[
        updated("active", 20, "\"w1\""),
        turn_frame("turn/completed", "w1", "completed"),
        turn_frame("turn/started", "w2", "inProgress"),
        updated("complete", 30, "\"w2\""),
        turn_frame("turn/completed", "w2", "completed"),
    ]);
    let active = goal("active", 0);
    let paused = goal("paused", 10);
    script_with(
        current,
        &[],
        &format!(
            r#"    *'"method":"turn/start"'*'Subagent completed'*)
      woken=1
      emit "{{\"id\":$id,\"result\":{{\"turn\":{{\"id\":\"w1\",\"startedAt\":null}}}}}}" ;;
    *'"method":"thread/resume"'*) emit "{{\"id\":$id,\"result\":{{\"thread\":{{\"id\":\"th1\",\"updatedAt\":1}}}}}}" ;;
    *'"method":"thread/goal/get"'*)
      if [ "${{goal_set:-0}}" = 1 ]; then current='{paused}'; else current='{current}'; fi
      if [ "${{goal_set:-0}}" = 1 ] && [ "${{gets:-0}}" -lt {gets} ]; then
        gets=$((${{gets:-0}} + 1))
        emit "{{\"id\":$id,\"error\":{{\"code\":-32603,\"message\":\"busy\"}}}}"
        continue
      fi
      emit "{{\"id\":$id,\"result\":{{\"goal\":$current}}}}" ;;
    *'"method":"thread/goal/set"'*'"status":"active"'*)
      if [ "${{woken:-0}}" = 1 ] && [ "${{sets:-0}}" -lt {sets} ]; then
        sets=$((${{sets:-0}} + 1))
        emit "{{\"id\":$id,\"error\":{{\"code\":-32603,\"message\":\"busy\"}}}}"
        continue
      fi
      goal_set=1
      emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{active}')}}}}"
      sleep 0.3
      if [ "${{woken:-0}}" = 1 ]; then
{wake}      else
{first}      fi ;;"#
        ),
    )
}

/// A stop check that answers `pending`, and how often it was asked.
fn stop_check(pending: bool) -> (GoalStopCheck, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let check: GoalStopCheck = Arc::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { pending })
    });
    (check, asked)
}

/// The statuses the session set on the goal, in order.
fn set_statuses(requests: &[Value]) -> Vec<Value> {
    requests
        .iter()
        .filter(|r| r["method"] == "thread/goal/set")
        .map(|r| r["params"]["status"].clone())
        .collect()
}

/// Runs a new goal until its run ends with the goal paused for a wake. Returns the goal row.
async fn pause_for_wake(fixture: &mut Fixture) -> Value {
    fixture.session.set_goal_stop_check(stop_check(true).0);
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, &format!("/goal {OBJECTIVE}")))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    let g1 = ids::provider_turn_id(DRIVER, "g1");
    assert_eq!(terminals(&events), [(g1, "completed".to_owned())]);
    events
        .iter()
        .rfind(|e| e["type"] == "provider_thread.updated")
        .expect("the paused goal shows before the run ends")["providerThread"]["goal"]
        .clone()
}

/// `goalsPausedForWake`: the run ends without the grace, the turn Codex already continued with
/// is stopped, and the wake turn resumes the same goal until Codex completes it.
#[tokio::test(flavor = "current_thread")]
async fn a_goal_pauses_for_a_delegated_wake_and_the_wake_turn_resumes_it() {
    let script = delegating_script("null");
    // `until_terminal` gives up long before this grace.
    let mut fixture = Fixture::open("wake", &script, Duration::from_secs(60)).await;
    let paused = pause_for_wake(&mut fixture).await;
    assert_eq!(paused["status"], "paused");
    assert_eq!(paused["objective"], OBJECTIVE);

    fixture.session.set_goal_stop_check(stop_check(false).0);
    fixture
        .session
        .start_turn(turn(&fixture.thread, 2, "Subagent completed: tests"))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    let w2 = ids::provider_turn_id(DRIVER, "w2");
    assert_eq!(terminals(&events), [(w2, "completed".to_owned())]);
    let goals = goal_statuses(&events);
    assert!(goals.contains(&json!("active")), "{goals:?}");
    assert_eq!(goals.last(), Some(&json!("complete")));

    let requests = fixture.requests();
    let interrupted: Vec<&Value> = requests
        .iter()
        .filter(|r| r["method"] == "turn/interrupt")
        .map(|r| &r["params"]["turnId"])
        .collect();
    assert_eq!(interrupted, ["g2"]);
    let wake = requests
        .iter()
        .position(|r| r["params"]["input"][0]["text"] == "Subagent completed: tests")
        .expect("the wake's own text starts the turn");
    assert_eq!(set_statuses(&requests[wake..]), ["active"]);
    assert!(!methods(&requests).contains(&"thread/goal/clear"));
    assert_eq!(
        requests
            .iter()
            .filter(|r| r["params"]["objective"].is_string())
            .count(),
        1,
        "the goal is set once"
    );
    fixture.finish().await;
}

/// With no delegated work pending, Codex's continuation stays in the run. An ordinary turn
/// never asks, whatever is pending.
#[tokio::test(flavor = "current_thread")]
async fn a_goal_without_a_pending_wake_continues_and_plain_turns_never_ask() {
    let mut frames = vec![
        updated("active", 0, "\"g1\""),
        turn_frame("turn/completed", "g1", "completed"),
        turn_frame("turn/started", "g2", "inProgress"),
        updated("complete", 1200, "\"g2\""),
        turn_frame("turn/completed", "g2", "completed"),
    ];
    // The goal turn outlives its activation, as a model turn does.
    frames[0] = format!("{}'; sleep 0.3; emit '{}", frames[0], frames[0]);
    let script = script("null", &frames);
    let mut fixture = Fixture::open("no-wake", &script, Duration::from_secs(5)).await;
    let (check, asked) = stop_check(false);
    fixture.session.set_goal_stop_check(check);
    fixture
        .session
        .start_turn(turn(&fixture.thread, 1, &format!("/goal {OBJECTIVE}")))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    let g2 = ids::provider_turn_id(DRIVER, "g2");
    assert_eq!(terminals(&events), [(g2, "completed".to_owned())]);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let requests = fixture.requests();
    assert_eq!(set_statuses(&requests), ["paused", "active"]);
    assert!(!methods(&requests).contains(&"turn/interrupt"));

    let (check, asked) = stop_check(true);
    fixture.session.set_goal_stop_check(check);
    fixture
        .session
        .start_turn(turn(&fixture.thread, 2, "plain request"))
        .await
        .unwrap();
    fixture.until_terminal().await;
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    assert_eq!(
        methods(&fixture.requests()[requests.len()..]),
        ["turn/start"]
    );
    fixture.finish().await;
}

/// The engine closes an idle session while delegated work runs. A new session resumes the goal
/// from the stored row, but not one the user paused.
#[tokio::test(flavor = "current_thread")]
async fn a_reopened_session_resumes_only_a_goal_paused_for_a_wake() {
    let script = delegating_script(&goal("paused", 10));
    let mut fixture = Fixture::open("wake-reopen", &script, Duration::from_secs(60)).await;
    let for_wake = pause_for_wake(&mut fixture).await;
    let mut by_user = for_wake.clone();
    by_user.as_object_mut().unwrap().remove("lastCheck");
    for (id, row, resumes) in [("s2", by_user, false), ("s3", for_wake, true)] {
        fixture.session.close().await;
        let before = fixture.requests().len();
        let OpenedSession {
            session, events, ..
        } = open_session(&fixture.provider, id).await;
        (fixture.session, fixture.events) = (session, events);
        let mut thread = to_json(&fixture.thread);
        thread["goal"] = row;
        // What the engine stored: the contract's fields only.
        let stored: ProviderThread = from_json(thread).unwrap();
        let thread = fixture
            .session
            .ensure_thread(EnsureThreadInput {
                thread_id: "t1".into(),
                title: None,
                model_selection: selection(),
                runtime_policy: policy(),
                existing_provider_thread: Some(stored),
            })
            .await
            .unwrap();
        let text = if resumes {
            "Subagent completed: tests"
        } else {
            "plain request"
        };
        fixture
            .session
            .start_turn(turn(&thread, 2, text))
            .await
            .unwrap();
        let events = fixture.until_terminal().await;
        let requests = fixture.requests()[before..].to_vec();
        if resumes {
            assert_eq!(set_statuses(&requests), ["active"]);
            assert_eq!(goal_statuses(&events).last(), Some(&json!("complete")));
        } else {
            assert!(set_statuses(&requests).is_empty(), "{requests:?}");
        }
    }
    fixture.finish().await;
}

/// `/goal pause` while the goal waits is the user's decision: the wake leaves it paused.
#[tokio::test(flavor = "current_thread")]
async fn a_wake_does_not_resume_a_goal_the_user_paused_meanwhile() {
    let script = delegating_script(&goal("paused", 10));
    let mut fixture = Fixture::open("wake-user-pause", &script, Duration::from_secs(60)).await;
    pause_for_wake(&mut fixture).await;
    fixture
        .session
        .start_turn(turn(&fixture.thread, 2, "/goal pause"))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    let row = &events
        .iter()
        .rfind(|e| e["type"] == "provider_thread.updated")
        .unwrap()["providerThread"]["goal"];
    assert_eq!(row["status"], "paused");
    assert!(row.get("lastCheck").is_none(), "{row}");
    let before = fixture.requests().len();
    fixture
        .session
        .start_turn(turn(&fixture.thread, 3, "plain request"))
        .await
        .unwrap();
    fixture.until_terminal().await;
    assert_eq!(methods(&fixture.requests()[before..]), ["turn/start"]);
    fixture.finish().await;
}

/// A goal turn that ends before its goal is active is asked about when the grace ends.
#[tokio::test(flavor = "current_thread")]
async fn a_goal_turn_that_ends_during_activation_still_waits_for_the_wake() {
    let case = format!(
        r#"    *'"method":"thread/goal/set"'*'"status":"active"'*)
      emit '{completed}'
      sleep 0.1
      emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{active}')}}}}" ;;"#,
        completed = turn_frame("turn/completed", "g1", "completed"),
        active = goal("active", 0),
    );
    let script = script_with("null", &[], &case);
    let mut fixture = Fixture::open("wake-grace", &script, Duration::from_millis(500)).await;
    let paused = pause_for_wake(&mut fixture).await;
    assert_eq!(paused["status"], "paused");
    assert_eq!(paused["lastCheck"], crate::mapper::WAITS_FOR_WAKE);
    fixture.finish().await;
}

/// `requests` without the stop of `g2`, the turn Codex went on with before the pause: it can
/// go out just after the paused run ended.
fn without_g2_stop(requests: &[Value]) -> Vec<Value> {
    requests
        .iter()
        .filter(|r| !(r["method"] == "turn/interrupt" && r["params"]["turnId"] == "g2"))
        .cloned()
        .collect()
}

/// How many attempts a goal request gets.
const ATTEMPTS: usize = 4;
const WAKE: &str = "Subagent completed: tests";

/// One rejected goal read and one rejected activation on the only wake: the same goal resumes
/// within it and completes, and the wake's turn is started once.
#[tokio::test(flavor = "current_thread")]
async fn the_only_wake_resumes_the_goal_after_transient_errors() {
    let script = failing_wake_script("null", 1, 1);
    let mut fixture = Fixture::open("wake-transient", &script, Duration::from_secs(60)).await;
    pause_for_wake(&mut fixture).await;
    fixture.session.set_goal_stop_check(stop_check(false).0);
    let before = fixture.requests().len();
    fixture
        .session
        .start_turn(turn(&fixture.thread, 2, WAKE))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    let w2 = ids::provider_turn_id(DRIVER, "w2");
    assert_eq!(terminals(&events), [(w2, "completed".to_owned())]);
    assert_eq!(goal_statuses(&events).last(), Some(&json!("complete")));
    assert_eq!(
        methods(&without_g2_stop(&fixture.requests()[before..])),
        [
            "thread/goal/get",
            "thread/goal/get",
            "turn/start",
            "thread/goal/set",
            "thread/goal/set"
        ]
    );
    fixture.finish().await;
}

/// When Codex never answers the goal read, the wake fails before Codex gets it, and the next
/// turn still resumes the goal.
#[tokio::test(flavor = "current_thread")]
async fn a_wake_that_cannot_read_the_goal_fails_and_keeps_the_wait() {
    let script = failing_wake_script("null", ATTEMPTS, 0);
    let mut fixture = Fixture::open("wake-unread", &script, Duration::from_secs(60)).await;
    pause_for_wake(&mut fixture).await;
    fixture.session.set_goal_stop_check(stop_check(false).0);
    let before = fixture.requests().len();
    let error = fixture
        .session
        .start_turn(turn(&fixture.thread, 2, WAKE))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("thread/goal/get"), "{error}");
    assert_eq!(
        methods(&without_g2_stop(&fixture.requests()[before..])),
        ["thread/goal/get"; ATTEMPTS]
    );
    fixture
        .session
        .start_turn(turn(&fixture.thread, 3, WAKE))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    assert_eq!(goal_statuses(&events).last(), Some(&json!("complete")));
    fixture.finish().await;
}

/// Codex rejects every activation while the accepted wake turn runs. The start is not reported
/// as failed: the run ends as failed only when Codex ended the interrupted turn. The thread
/// then takes the next turn, which resumes the goal.
#[tokio::test(flavor = "current_thread")]
async fn a_wake_turn_whose_goal_is_not_activated_ends_before_its_run_fails() {
    let script = failing_wake_script("null", 0, ATTEMPTS);
    let mut fixture = Fixture::open("wake-rejected", &script, Duration::from_secs(60)).await;
    pause_for_wake(&mut fixture).await;
    fixture.session.set_goal_stop_check(stop_check(false).0);
    let before = fixture.requests().len();
    fixture
        .session
        .start_turn(turn(&fixture.thread, 2, WAKE))
        .await
        .unwrap();
    let events = fixture.until_terminal().await;
    let w1 = ids::provider_turn_id(DRIVER, "w1");
    assert_eq!(turn_statuses(&events, &w1), ["running", "failed"]);
    assert_eq!(terminals(&events), [(w1, "failed".to_owned())]);
    let failure = &events.last().unwrap()["failure"];
    assert!(
        failure["message"]
            .as_str()
            .is_some_and(|m| m.contains("did not activate the goal") && m.contains("busy")),
        "{failure}"
    );
    let requests = fixture.requests()[before..].to_vec();
    let last = requests.last().unwrap();
    assert_eq!(last["method"], "turn/interrupt");
    assert_eq!(last["params"]["turnId"], "w1");
    fixture
        .session
        .start_turn(turn(&fixture.thread, 3, "plain request"))
        .await
        .unwrap();
    let requests = fixture.requests()[before + requests.len()..].to_vec();
    assert_eq!(
        methods(&requests),
        ["thread/goal/get", "turn/start", "thread/goal/set"]
    );
    assert_eq!(requests[2]["params"]["status"], "active");
    fixture.finish().await;
}

/// The wake turn completes while Codex still rejects the activation. Its run outlives the
/// grace: it goes on with the goal once activated, and else ends as failed.
#[tokio::test(flavor = "current_thread")]
async fn a_wake_turn_that_completes_during_the_retries_keeps_its_run() {
    for (rejected, turn_id, status) in [(2, "w2", "completed"), (ATTEMPTS, "w1", "failed")] {
        let case = format!(
            r#"    *'"method":"turn/start"'*'Subagent completed'*)
      woken=1
      emit "{{\"id\":$id,\"result\":{{\"turn\":{{\"id\":\"w1\",\"startedAt\":null}}}}}}" ;;
    *'"method":"thread/goal/get"'*'th1'*)
      if [ "${{woken:-x}}${{seen:-0}}" = x0 ]; then seen=1; current=null; else current='{paused}'; fi
      emit "{{\"id\":$id,\"result\":{{\"goal\":$current}}}}" ;;
    *'"method":"thread/goal/set"'*'"status":"active"'*)
      if [ "${{woken:-0}}" = 1 ]; then
        sets=$((${{sets:-0}} + 1))
        if [ "$sets" -le {rejected} ]; then
          emit "{{\"id\":$id,\"error\":{{\"code\":-32603,\"message\":\"busy\"}}}}"
          if [ "$sets" = 1 ]; then emit '{w1_completed}'; fi
          continue
        fi
        emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{active}')}}}}"
        emit '{active_update}'
        emit '{w2_started}'
        emit '{complete_update}'
        emit '{w2_completed}'
      else
        emit "{{\"id\":$id,\"result\":{{\"goal\":$(printf '%s' '{active}')}}}}"
        sleep 0.2
        emit '{g1_completed}'
      fi ;;"#,
            paused = goal("paused", 10),
            active = goal("active", 10),
            active_update = updated("active", 20, "null"),
            complete_update = updated("complete", 30, "\"w2\""),
            g1_completed = turn_frame("turn/completed", "g1", "completed"),
            w1_completed = turn_frame("turn/completed", "w1", "completed"),
            w2_started = turn_frame("turn/started", "w2", "inProgress"),
            w2_completed = turn_frame("turn/completed", "w2", "completed"),
        );
        let script = script_with("null", &[], &case);
        let mut fixture = Fixture::open("wake-ended", &script, Duration::from_millis(400)).await;
        pause_for_wake(&mut fixture).await;
        fixture.session.set_goal_stop_check(stop_check(false).0);
        fixture
            .session
            .start_turn(turn(&fixture.thread, 2, WAKE))
            .await
            .unwrap();
        let events = fixture.until_terminal().await;
        let turn_id = ids::provider_turn_id(DRIVER, turn_id);
        assert_eq!(terminals(&events), [(turn_id, status.to_owned())]);
        assert!(!methods(&fixture.requests()).contains(&"turn/interrupt"));
        fixture.finish().await;
    }
}

#[path = "session/protocol_tests.rs"]
mod protocol_tests;
