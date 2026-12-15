//! Running work, user attention, goal and unread completion read independently from the shell,
//! while `ShellState::activity` and `shell_thread_live` keep their combined answers.
#![expect(
    clippy::expect_used,
    reason = "test helpers panic on fixtures that do not decode, which fails the test"
)]

use conn_contract::{
    OrchestrationV2ProviderGoalStatus as GoalStatus, OrchestrationV2ShellStreamItem, from_json,
};
use conn_state::thread_details::shell_thread_live;
use conn_state::{
    PendingSubagentRequest, ShellState, ThreadActivity, ThreadAttention, ThreadShell,
    thread_running_work,
};
use serde_json::{Value, json};

const T0: &str = "2026-11-13T09:00:00.000Z";

fn thread_json(id: &str, edit: impl FnOnce(&mut Value)) -> Value {
    let mut value = json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": id,
        "projectId": "p",
        "title": format!("Thread {id}"),
        "providerInstanceId": "claudeAgent",
        "modelSelection": { "instanceId": "claudeAgent", "model": "claude-haiku-5-5" },
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": null,
        "worktreePath": null,
        "lineage": { "rootThreadId": id, "parentThreadId": null, "relationshipToParent": null },
        "forkedFrom": null,
        "activeProviderThreadId": null,
        "latestRunId": null,
        "activeRunId": null,
        "status": "idle",
        "pendingRuntimeRequest": null,
        "latestVisibleMessage": null,
        "latestUserMessageAt": null,
        "hasActionableProposedPlan": false,
        "itemCount": 0,
        "visibleItemCount": 0,
        "createdAt": T0,
        "updatedAt": T0,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "deletedAt": null
    });
    edit(&mut value);
    value
}

fn shell(threads: Vec<Value>) -> ShellState {
    let item: OrchestrationV2ShellStreamItem = from_json(json!({
        "kind": "snapshot",
        "snapshot": {
            "schemaVersion": 1,
            "snapshotSequence": 1,
            "projects": [],
            "threads": threads,
            "archivedThreads": []
        }
    }))
    .expect("snapshot decodes");
    let mut state = ShellState::default();
    state.apply(item);
    state
}

fn find<'a>(state: &'a ShellState, id: &str) -> &'a ThreadShell {
    state.find_thread(id).expect("thread is in the shell")
}

/// A running thread with an active goal and an unread earlier completion.
fn running_with_goal(t: &mut Value) {
    t["status"] = json!("running");
    t["activeRunId"] = json!("run-1");
    t["goal"] = json!({ "objective": "Ship it", "status": "active" });
    t["latestRunCompletedAt"] = json!("2026-11-13T09:05:00.000Z");
    t["lastVisitedAt"] = json!("2026-11-13T09:01:00.000Z");
}

fn request(kind: &str) -> Value {
    json!({ "id": format!("req-{kind}"), "kind": kind, "createdAt": T0 })
}

fn subagent_of(parent: &str, kind: &str) -> impl FnOnce(&mut Value) {
    let parent = parent.to_owned();
    let request = request(kind);
    move |t| {
        t["lineage"]["rootThreadId"] = json!(parent);
        t["lineage"]["parentThreadId"] = json!(parent);
        t["lineage"]["relationshipToParent"] = json!("subagent");
        t["status"] = json!("running");
        t["pendingRuntimeRequest"] = request;
    }
}

#[test]
fn a_running_thread_keeps_running_work_and_goal_beside_each_kind_of_attention() {
    let cases: Vec<(&str, Vec<Value>, ThreadAttention)> = vec![
        (
            "approval",
            vec![thread_json("t", |t| {
                running_with_goal(t);
                t["pendingRuntimeRequest"] = request("command");
            })],
            ThreadAttention {
                approval: true,
                ..ThreadAttention::default()
            },
        ),
        (
            "question",
            vec![thread_json("t", |t| {
                running_with_goal(t);
                t["pendingRuntimeRequest"] = request("user_input");
            })],
            ThreadAttention {
                question: true,
                ..ThreadAttention::default()
            },
        ),
        (
            "guest message",
            vec![thread_json("t", |t| {
                running_with_goal(t);
                t["pendingGuestMessageCount"] = json!(1);
            })],
            ThreadAttention {
                guest_messages: 1,
                ..ThreadAttention::default()
            },
        ),
        (
            "subagent request",
            vec![
                thread_json("t", running_with_goal),
                thread_json("child", subagent_of("t", "command")),
            ],
            ThreadAttention {
                subagent_request: Some(PendingSubagentRequest::Approval),
                ..ThreadAttention::default()
            },
        ),
    ];
    for (label, threads, attention) in cases {
        let state = shell(threads);
        let status = state.thread_status("t").expect("status for a known thread");
        assert!(status.running, "{label}: running work stays visible");
        assert_eq!(status.attention, attention, "{label}: attention");
        assert!(status.attention.is_needed(), "{label}: attention is needed");
        assert_eq!(status.goal, Some(GoalStatus::Active), "{label}: goal");
        assert!(status.unread, "{label}: unread completion");
        assert!(
            thread_running_work(find(&state, "t")),
            "{label}: running-work predicate"
        );
    }
}

#[test]
fn clearing_the_request_keeps_running_work_and_goal() {
    for kind in ["command", "user_input"] {
        let state = shell(vec![thread_json("t", |t| {
            running_with_goal(t);
            t["pendingRuntimeRequest"] = request(kind);
        })]);
        assert!(
            state
                .thread_status("t")
                .expect("status")
                .attention
                .is_needed(),
            "{kind}: asks before it clears"
        );

        let mut state = state;
        let cleared: OrchestrationV2ShellStreamItem = from_json(json!({
            "kind": "thread.updated",
            "sequence": 2,
            "location": "active",
            "thread": thread_json("t", running_with_goal)
        }))
        .expect("thread upsert decodes");
        state.apply(cleared);

        let status = state.thread_status("t").expect("status");
        assert!(status.running, "{kind}: still running");
        assert_eq!(status.goal, Some(GoalStatus::Active), "{kind}: goal kept");
        assert_eq!(
            status.attention,
            ThreadAttention::default(),
            "{kind}: attention cleared"
        );
        assert_eq!(
            state.activity("t"),
            ThreadActivity::Working,
            "{kind}: activity returns to Working"
        );
    }
}

#[test]
fn an_idle_thread_with_pending_attention_or_parked_background_work_is_not_running() {
    let cases: Vec<(&str, Value)> = vec![
        (
            "async question on idle",
            thread_json("t", |t| {
                t["pendingRuntimeRequest"] = json!({
                    "id": "q", "kind": "user_input", "createdAt": T0, "blocking": false
                });
            }),
        ),
        (
            "async question on completed",
            thread_json("t", |t| {
                t["status"] = json!("completed");
                t["pendingRuntimeRequest"] = json!({
                    "id": "q", "kind": "user_input", "createdAt": T0, "blocking": false
                });
            }),
        ),
        (
            "guest message on completed",
            thread_json("t", |t| {
                t["status"] = json!("completed");
                t["pendingGuestMessageCount"] = json!(2);
            }),
        ),
        (
            "parked background tasks",
            thread_json("t", |t| {
                t["pendingBackgroundTasks"] = json!([{ "kind": "subagent", "taskId": "s" }]);
            }),
        ),
    ];
    for (label, thread) in cases {
        let state = shell(vec![thread]);
        let status = state.thread_status("t").expect("status");
        assert!(!status.running, "{label}: no running work");
        assert!(
            !thread_running_work(find(&state, "t")),
            "{label}: running-work predicate"
        );
        assert_eq!(status.goal, None, "{label}: no goal");
    }

    let parked = shell(vec![thread_json("t", |t| {
        t["pendingBackgroundTasks"] = json!([{ "kind": "subagent", "taskId": "s" }]);
    })]);
    assert!(
        shell_thread_live(find(&parked, "t")),
        "the sidebar still reads parked work as live"
    );
}

#[test]
fn auth_refresh_is_never_attention() {
    for status in ["running", "idle"] {
        let state = shell(vec![thread_json("t", |t| {
            t["status"] = json!(status);
            t["pendingRuntimeRequest"] = request("auth_refresh");
        })]);
        let summary = state.thread_status("t").expect("status");
        assert_eq!(
            summary.attention,
            ThreadAttention::default(),
            "{status}: auth refresh asks nothing"
        );
        assert!(!summary.attention.is_needed(), "{status}: not needed");
        assert_eq!(summary.running, status == "running", "{status}: running");
    }

    let parent = shell(vec![
        thread_json("t", |t| t["status"] = json!("running")),
        thread_json("child", subagent_of("t", "auth_refresh")),
    ]);
    assert_eq!(
        parent.thread_status("t").expect("status").attention,
        ThreadAttention::default(),
        "a child's auth refresh does not roll up"
    );
}

#[test]
fn activity_and_shell_thread_live_keep_their_combined_answers() {
    for kind in ["command", "permission", "user_input"] {
        let state = shell(vec![thread_json("t", |t| {
            running_with_goal(t);
            t["pendingRuntimeRequest"] = request(kind);
        })]);
        assert_eq!(
            state.activity("t"),
            ThreadActivity::NeedsAttention,
            "{kind}: activity stays NeedsAttention"
        );
        assert!(
            !shell_thread_live(find(&state, "t")),
            "{kind}: shell_thread_live stays false"
        );
    }

    let guest = shell(vec![thread_json("t", |t| {
        running_with_goal(t);
        t["pendingGuestMessageCount"] = json!(1);
    })]);
    assert_eq!(
        guest.activity("t"),
        ThreadActivity::NeedsAttention,
        "a guest message keeps NeedsAttention"
    );

    let child = shell(vec![
        thread_json("t", running_with_goal),
        thread_json("child", subagent_of("t", "command")),
    ]);
    assert_eq!(
        child.activity("t"),
        ThreadActivity::NeedsAttention,
        "a child request keeps NeedsAttention"
    );
    assert!(
        shell_thread_live(find(&child, "t")),
        "shell_thread_live ignores child requests"
    );

    assert!(
        shell(vec![thread_json("t", |_| {})])
            .thread_status("missing")
            .is_none(),
        "an unknown thread has no status"
    );
}
