//! `conn-state`'s shared open-thread replay (`open_thread_transitions.json`) through the Mac
//! app: each step sets the real shell row (or leaves it out, as a cached reopen before the shell
//! arrives) and a real timeline, then reads the app's own projection, the goal strip, the request
//! stack and the sidebar badge.

use conn_contract::from_json;
use conn_state::sidebar_rows::{
    OpenActivity, OpenGoalStatus, OpenRequestKind, OpenThreadState, OpenTimelineFacts,
};
use conn_state::{ThreadState, TimelineEntry, TurnItemStatus};
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext};
use serde_json::{Value, json};

use super::{kitchen_sink_shell, labelled, mount_app, settle_timeline};
use crate::app::ConnMacApp;

const FIXTURE: &str =
    include_str!("../../../../../../crates/conn-state/tests/fixtures/open_thread_transitions.json");
const STREAM: &str =
    include_str!("../../../../../../crates/conn-state/tests/fixtures/thread_turn_stream.json");

const THREAD: &str = "thread-selected";
const ROW_TITLE: &str = "Selected kitchen-sink thread";
const PROVIDER_THREAD: &str = "provider-thread:codex:open";

fn goal_status_name(status: OpenGoalStatus) -> &'static str {
    match status {
        OpenGoalStatus::Checking => "checking",
        OpenGoalStatus::Active => "active",
        OpenGoalStatus::Paused => "paused",
        OpenGoalStatus::Blocked => "blocked",
        OpenGoalStatus::UsageLimited => "usage_limited",
        OpenGoalStatus::BudgetLimited => "budget_limited",
        OpenGoalStatus::RunFailed => "run_failed",
        OpenGoalStatus::Complete => "complete",
    }
}

fn activity_name(activity: OpenActivity) -> &'static str {
    match activity {
        OpenActivity::Disconnected => "disconnected",
        OpenActivity::Idle => "idle",
        OpenActivity::Working => "working",
        OpenActivity::Waiting => "waiting",
        OpenActivity::Failed => "failed",
    }
}

/// The four facts and the stale cards in the fixture's words.
fn state_json(state: &OpenThreadState, stale: &[String]) -> Value {
    json!({
        "goal": state.goal.as_ref().map(|goal| json!({
            "objective": goal.objective,
            "status": goal_status_name(goal.status),
        })),
        "activity": activity_name(state.activity),
        "pendingRequest": state.pending_request.as_ref().map(|request| json!({
            "kind": match request.kind {
                OpenRequestKind::Approval => "approval",
                OpenRequestKind::Question => "question",
            },
            "child": request.child,
            "requestId": request.request_id,
            "entryId": request.entry_id,
        })),
        "unread": state.unread,
        "staleTimelineRequests": stale,
    })
}

/// The goal strip's chip for an expected goal status.
fn chip(status: &str) -> &'static str {
    match status {
        "checking" => "Checking",
        "active" => "Active",
        "paused" => "Paused",
        "blocked" => "Blocked",
        "usage_limited" => "Usage limit",
        "budget_limited" => "Budget limit",
        "run_failed" => "Error",
        "complete" => "Met",
        other => panic!("unknown goal status {other}"),
    }
}

/// The sidebar badge label for a winning attention that beats the row's working children.
fn badge(attention: &str) -> Option<&'static str> {
    Some(match attention {
        "approval" => "Waiting",
        "question" => "Question",
        "goal_checking" => "Goal",
        "goal_active" => "Goal set",
        "goal_paused" => "Goal paused",
        "goal_limited" => "Goal hit a limit",
        "goal_met" => "Goal met",
        "goal_blocked" => "Goal blocked",
        "goal_run_failed" => "Goal run failed",
        _ => return None,
    })
}

/// The kitchen-sink shell with the open thread's row as the step's `shell`, or without it.
fn shell_for(fixture: &Value, patch: &Value) -> conn_state::ShellState {
    let mut shell = kitchen_sink_shell();
    let index = shell
        .threads
        .iter()
        .position(|t| t.id == THREAD)
        .expect("the kitchen-sink thread");
    let Some(patch) = patch.as_object() else {
        shell.threads.remove(index);
        return shell;
    };
    let mut row = conn_contract::to_json(&shell.threads[index]);
    for (key, field) in fixture["base"].as_object().expect("base") {
        if !matches!(key.as_str(), "id" | "projectId" | "title" | "lineage") {
            row[key] = field.clone();
        }
    }
    for (key, field) in patch {
        row[key] = field.clone();
    }
    shell.threads[index] = from_json(row).expect("the step's shell row decodes");
    shell
}

/// A real timeline for the step's `timeline`: the thread's record, its active provider thread
/// with the retained goal, and the pending question and approval cards.
fn timeline_for(timeline: &Value, revision: u64) -> ThreadState {
    let mut state = ThreadState::new(THREAD);
    if timeline.is_null() {
        return state;
    }
    let frames: Vec<Value> = serde_json::from_str(STREAM).expect("stream fixture");
    let mut snapshot = frames[0].clone();
    snapshot["projection"]["thread"]["id"] = json!(THREAD);
    snapshot["projection"]["thread"]["providerInstanceId"] = json!("codex");
    snapshot["projection"]["thread"]["activeProviderThreadId"] = json!(PROVIDER_THREAD);
    let mut provider_thread = json!({
        "id": PROVIDER_THREAD, "driver": "codex", "providerInstanceId": "codex",
        "providerSessionId": "provider-session:open", "appThreadId": THREAD,
        "ownerNodeId": null, "nativeThreadRef": null, "nativeConversationHeadRef": null,
        "status": "idle", "firstRunOrdinal": 1, "lastRunOrdinal": 1, "handoffIds": [],
        "forkedFrom": null, "createdAt": "2026-12-01T10:00:00.000Z",
        "updatedAt": "2026-12-01T10:00:00.000Z",
    });
    if let Some(goal) = timeline.get("goal") {
        provider_thread["goal"] = goal.clone();
    }
    snapshot["projection"]["providerThreads"] = json!([provider_thread]);
    state.apply(serde_json::from_value(snapshot).expect("snapshot decodes"));

    let facts: OpenTimelineFacts =
        serde_json::from_value(timeline.clone()).expect("timeline facts decode");
    assert_eq!(
        state.goal_field().map(|g| g.cloned()),
        facts.goal,
        "the timeline retains the step's goal field"
    );
    state.synchronized = facts.synchronized;
    state.working = facts.working;
    state.entries.clear();
    for card in &facts.questions {
        state.entries.push(TimelineEntry::UserInputRequest {
            id: card.entry_id.clone(),
            request_id: card.request_id.clone(),
            title: Some("Replay question".to_owned()),
            questions: Vec::new(),
            status: TurnItemStatus::Pending,
            pending: true,
            answers: Vec::new(),
            dismissible: true,
            created_at: Some("2026-12-01T10:01:00.000Z".to_owned()),
        });
    }
    for card in &facts.approvals {
        state.entries.push(TimelineEntry::Approval {
            id: card.entry_id.clone(),
            title: "cargo test --workspace".to_owned(),
            detail: None,
        });
        state
            .approval_requests
            .insert(card.entry_id.clone(), card.request_id.clone());
        state.pending_requests.insert(
            card.request_id.clone(),
            conn_state::PendingRequest {
                answerable: true,
                supports_feedback: false,
            },
        );
    }
    state.revision = revision;
    state
}

fn render(cx: &mut TestAppContext, window: AnyWindowHandle) {
    settle_timeline(cx, window);
}

fn set_step(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    shell: conn_state::ShellState,
    timeline: ThreadState,
) {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_thread_for_test(THREAD.to_owned(), timeline, cx);
        });
    });
    render(cx, window);
}

#[gpui_kit::test]
fn open_thread_transitions_replay_through_the_mac_app(cx: &mut TestAppContext) {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let (window, app) = mount_app(cx);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let steps = fixture["steps"].as_array().expect("steps");
    assert!(steps.len() >= 20);
    for (index, step) in steps.iter().enumerate() {
        let name = step["name"].as_str().expect("name");
        let expect = &step["expect"];
        let connected = step["connected"].as_bool().expect("connected");
        // A child's request comes from the shell's child rows, which this kitchen-sink row
        // does not own; the shared projection covers it in `conn-state`.
        if !step["child"].is_null() {
            continue;
        }
        let revision = 9_000_000_000 + u64::try_from(index).expect("index");
        set_step(
            cx,
            window,
            &app,
            shell_for(&fixture, &step["shell"]),
            timeline_for(&step["timeline"], revision),
        );

        // The app's own projection: shell row, else the open thread's record and timeline.
        let open = cx
            .read(|cx| app.read(cx).open_thread_projection())
            .expect("an open thread");
        assert_eq!(open.thread_id, THREAD);
        let mut actual = state_json(&open.state, &open.stale);
        let mut expected = expect.clone();
        for key in ["listed", "sidebar"] {
            expected.as_object_mut().expect("expect").remove(key);
        }
        if !connected {
            // The mounted app has no lost environment; a lost one changes only the activity,
            // as the sidebar's Disconnected rule (`status_badges`) decides.
            assert_eq!(expect["activity"], "disconnected", "step {name}");
            let mut disconnected = open.state.clone();
            disconnected.activity = OpenActivity::Disconnected;
            actual = state_json(&disconnected, &open.stale);
        }
        assert_eq!(actual, expected, "step {name}: open thread state");
        assert_eq!(
            cx.read(|cx| chat.read(cx).open_thread().cloned()),
            Some(open.state.clone()),
            "step {name}: the chat holds the app's state"
        );

        // The goal strip reads the shared goal, a met goal included once seen.
        let banner = cx.read(|cx| chat.read(cx).goal_banner_for_test());
        match expect["goal"].as_object() {
            Some(goal) => {
                let banner = banner.unwrap_or_else(|| panic!("step {name}: a goal strip"));
                assert_eq!(
                    banner.objective,
                    goal["objective"].as_str().expect("objective")
                );
                assert_eq!(
                    banner.status.label(),
                    chip(goal["status"].as_str().expect("status")),
                    "step {name}: chip"
                );
            }
            None => assert!(
                banner.is_none_or(|b| b.status.label() == "Cleared"),
                "step {name}: no goal strip but a cleared marker"
            ),
        }

        // The request stack offers the pending card, and never a stale one.
        let stack = cx.read(|cx| chat.read(cx).request_stack_order_for_test());
        if let Some(entry) = expect["pendingRequest"]["entryId"].as_str() {
            let kind = expect["pendingRequest"]["kind"].as_str().expect("kind");
            assert_eq!(stack, [format!("{kind}:{entry}")], "step {name}: stack");
        }
        for stale in expect["staleTimelineRequests"].as_array().expect("stale") {
            let stale = stale.as_str().expect("entry id");
            assert!(
                !stack.iter().any(|key| key.ends_with(stale)),
                "step {name}: the stale card {stale} stays out of the stack"
            );
        }

        // The sidebar row wears the same winning badge, when listed.
        if let Some(label) = expect["sidebar"].as_str().and_then(badge) {
            assert!(
                labelled(cx, window, &format!("{label}: {ROW_TITLE}")),
                "step {name}: sidebar {label}"
            );
        }
    }
}

/// A question the user was answering when the timeline fell behind keeps its draft: the card
/// leaves the stack while stale and returns with what was typed once the timeline confirms it.
#[gpui_kit::test]
fn a_stale_question_keeps_its_card_and_returns_when_confirmed(cx: &mut TestAppContext) {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    let (window, app) = mount_app(cx);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let running = json!({ "status": "running", "activeRunId": "run-1" });
    let card = json!({ "entryId": "item-q1", "requestId": "req-q1" });
    let timeline = |synchronized: bool| json!({ "synchronized": synchronized, "working": true, "questions": [card.clone()] });
    set_step(
        cx,
        window,
        &app,
        shell_for(&fixture, &running),
        timeline_for(&timeline(true), 9_100_000_000),
    );
    let stack =
        |cx: &mut TestAppContext| cx.read(|cx| chat.read(cx).request_stack_order_for_test());
    assert_eq!(stack(cx), ["question:item-q1"]);
    let pending = |cx: &mut TestAppContext| cx.read(|cx| chat.read(cx).pending_card_ids_for_test());

    set_step(
        cx,
        window,
        &app,
        shell_for(&fixture, &running),
        timeline_for(&timeline(false), 9_100_000_001),
    );
    assert!(stack(cx).is_empty(), "stale while the timeline catches up");
    assert_eq!(pending(cx), ["item-q1"], "the card and its draft stay");

    set_step(
        cx,
        window,
        &app,
        shell_for(&fixture, &running),
        timeline_for(&timeline(true), 9_100_000_002),
    );
    assert_eq!(stack(cx), ["question:item-q1"], "confirmed again");
}
