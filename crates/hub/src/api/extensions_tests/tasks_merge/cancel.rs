//! `task:cancel` closes the task's pull request (`task/cancel`), and a task pull request closed without a merge cancels
//! its task (`task/publish-and-merge`), against the mock GitHub: a queued pull request is taken out of the merge queue
//! and closed before anything is torn down, GitHub that cannot be reached leaves the task as it was, a pull request Orbit
//! can never close does not hold the cancel, and a merge that wins the race is recorded instead.

use axum::http::Method;

use super::reconcile::{auto_merge_project, merged_at, owner, standalone, tick};
use super::webhook::{awaiting_feedback, build_node_online, deliver_signed, operations};
use super::*;

/// The build node removes the task Instance and reports its task checkout clean at [`HEAD`].
fn cancel_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
        rpc::kind::TASK_WORK => Ok(json!({
            "readAt": "2026-12-20T10:00:00.000Z", "state": "clean", "truncated": false,
            "checkouts": [{
                "path": orbit_proto::INSTANCE_WORKSPACE, "projectId": "p1", "threadIds": [], "reason": null,
                "work": {
                    "state": "clean", "branch": "task", "headCommit": HEAD, "hasRemote": true,
                    "hasUpstream": true, "aheadOfUpstream": 0, "behindUpstream": 0, "stashes": 0,
                    "unpushed": {"count": 0, "head": 0, "branches": [], "commits": [], "truncated": false},
                    "uncommitted": {"files": 0, "insertions": 0, "deletions": 0, "paths": [], "truncated": false}
                }
            }]
        })),
        rpc::kind::TASK_HISTORY => Ok(crate::api::tests::history_answer(params)),
        rpc::kind::TASK_METRICS => Ok(json!({"usage":{"Err":""}, "line_diff":{"Err":""}})),
        _ => Ok(json!({})),
    }
}

fn cancel_app(github: &MockGitHub, reviewers: Option<&'static str>) -> Application {
    merge_app_with(Arc::clone(github), cancel_node_order, reviewers)
}

const REPOSITORY_PULLS: &str = "/repos/acme/probe-project/pulls";

/// A published waiting task of a Project with `auto_merge` on, whose pull request `number` is open on GitHub.
async fn published(s: &TestState, github: &MockGitHub, number: u64) -> (i64, i64) {
    let (task, instance) = unpublished(s).await;
    publication(task, number, HEAD).await;
    github
        .lock()
        .unwrap()
        .pulls
        .insert(number, pull_json(number, BRANCH));
    (task, instance)
}

/// A waiting task of a Project with `auto_merge` on, awake on the online build node.
async fn unpublished(s: &TestState) -> (i64, i64) {
    let project = auto_merge_project(s).await;
    db::insert_node(BUILD_NODE, "10.44.0.42", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    build_node_online(s).await;
    let (task, instance) = task(project, BRANCH, BUILD_NODE).await;
    awaiting_feedback(task, instance, 61).await;
    (task, instance)
}

/// Runs `task:cancel` with `body` and answers its settled Operation.
async fn cancel(app: &Application, s: &TestState, task: i64, body: Option<Value>) -> db::Operation {
    let (status, answer) = call(
        s,
        Method::POST,
        &format!("/api/v1/tasks/{task}/cancel"),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
    let id = answer["data"]["id"].as_str().unwrap().parse().unwrap();
    settled(app, id, task).await
}

async fn status(task: i64) -> String {
    db::sql("SELECT status FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap()
}

/// The task still has its Instance, and the node was never asked to destroy one.
async fn kept(s: &TestState, task: i64, instance: i64) {
    assert_eq!(status(task).await, "waiting_for_review");
    assert!(instances::get(instance).await.unwrap().is_some());
    assert!(
        !s.bus
            .agent()
            .unwrap()
            .runs()
            .iter()
            .any(|run| run.kind == action::INSTANCE_DESTROY)
    );
}

/// Waits until a background reaction started an Operation of `kind`, and settles it.
async fn started(app: &Application, kind: &str, task: i64) -> db::Operation {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        crate::extensions::settle_background().await;
        if let Some(op) = operations(kind).await.pop() {
            return settled(app, op.id, task).await;
        }
        assert!(tokio::time::Instant::now() < deadline, "no {kind} started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn closed(number: u64, merged: bool) -> Value {
    json!({"action": "closed", "pull_request": {"number": number, "head": {"sha": HEAD}, "merged": merged}})
}

#[tokio::test]
async fn task_cancel_dequeues_and_closes_its_pull_request_before_the_teardown() {
    let github = MockGitHub::default();
    let app = cancel_app(&github, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = published(&s, &github, 61).await;
        github.lock().unwrap().queued.push(61);
        requests(&github);

        let op = cancel(&app, &s, task, Some(json!({"force": true}))).await;
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        assert_eq!(status(task).await, "cancelled");
        assert!(github.lock().unwrap().queued.is_empty());
        assert_eq!(github.lock().unwrap().closed, [61]);
        let sent = requests(&github);
        let dequeue = sent
            .iter()
            .position(|line| line == "POST /graphql")
            .unwrap();
        let close = sent
            .iter()
            .position(|line| *line == format!("PATCH {REPOSITORY_PULLS}/61"))
            .unwrap();
        assert!(dequeue < close, "{sent:?}");
        let destroyed = s
            .bus
            .agent()
            .unwrap()
            .runs()
            .iter()
            .filter(|run| run.kind == action::INSTANCE_DESTROY)
            .count();
        assert_eq!(destroyed, 1);

        // The closed webhook that follows finds the task cancelled; a repeated cancel asks GitHub nothing.
        assert_eq!(
            deliver_signed(&s, "pull_request", &closed(61, false)).await["data"]["handled"],
            "ignored"
        );
        let op = cancel(&app, &s, task, None).await;
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        assert!(requests(&github).is_empty());
        assert_eq!(operations("tasks.cancel").await.len(), 2);
    })
    .await;
}

#[tokio::test]
async fn task_cancel_changes_nothing_while_github_cannot_be_reached() {
    let github = MockGitHub::default();
    let app = cancel_app(&github, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = published(&s, &github, 61).await;
        github.lock().unwrap().pull_fails = true;
        for body in [None, Some(json!({"force": true}))] {
            let op = cancel(&app, &s, task, body).await;
            assert_eq!(op.status, db::Status::Failed);
            assert_eq!(op.error_code.as_deref(), Some("github.unavailable"));
            kept(&s, task, instance).await;
        }
        assert!(github.lock().unwrap().closed.is_empty());

        // GitHub is back: the repeated cancel closes the pull request and ends the task.
        github.lock().unwrap().pull_fails = false;
        let op = cancel(&app, &s, task, Some(json!({"force": true}))).await;
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        assert_eq!(github.lock().unwrap().closed, [61]);
        assert_eq!(status(task).await, "cancelled");
    })
    .await;
}

#[tokio::test]
async fn task_cancel_goes_on_when_orbit_can_never_close_the_pull_request() {
    // Gone, from a fork, and opened by someone else than the Orbit GitHub App.
    for number in [61, 46, 44] {
        let github = MockGitHub::default();
        let app = cancel_app(&github, None);
        app.scope(async || {
            let s = state(&app).await;
            let (task, _) = unpublished(&s).await;
            publication(task, number, HEAD).await;
            if number == 61 {
                github.lock().unwrap().gone.push(61);
            }
            let op = cancel(&app, &s, task, Some(json!({"force": true}))).await;
            assert_eq!(op.status, db::Status::Succeeded, "{number}: {op:?}");
            assert_eq!(status(task).await, "cancelled", "{number}");
            assert!(github.lock().unwrap().closed.is_empty(), "{number}");
        })
        .await;
    }
}

#[tokio::test]
async fn a_merge_that_wins_the_race_with_task_cancel_is_recorded_and_ends_the_task() {
    let github = MockGitHub::default();
    let app = cancel_app(&github, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = published(&s, &github, 61).await;
        github.lock().unwrap().merge_on_close = true;

        let op = cancel(&app, &s, task, Some(json!({"force": true}))).await;
        assert_eq!(op.status, db::Status::Failed);
        assert_eq!(op.error_code.as_deref(), Some("tasks.not_cancellable"));
        assert!(merged_at(task).await.is_some());
        assert!(github.lock().unwrap().closed.is_empty());
        // The merge's own end follows, as its webhook's would: the task waited for review, so it completes, and that
        // end, not the refused cancel, removes the Instance.
        let end = started(&app, "tasks.complete", task).await;
        assert_eq!(end.status, db::Status::Succeeded, "{end:?}");
        assert_eq!(status(task).await, "completed");
        assert!(instances::get(instance).await.unwrap().is_none());
    })
    .await;
}

#[tokio::test]
async fn a_task_pull_request_closed_without_a_merge_cancels_its_task() {
    let github = MockGitHub::default();
    let app = cancel_app(&github, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = published(&s, &github, 61).await;
        github
            .lock()
            .unwrap()
            .pulls
            .insert(70, standalone(70, owner()));

        // Reopened before the live read: nothing changes.
        assert_eq!(
            deliver_signed(&s, "pull_request", &closed(61, false)).await["data"]["handled"],
            "scheduled"
        );
        crate::extensions::settle_background().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(operations("tasks.cancel").await.is_empty());
        assert_eq!(status(task).await, "waiting_for_review");

        // A standalone pull request matches no task.
        github.lock().unwrap().pulls.get_mut(&70).unwrap()["state"] = json!("closed");
        assert_eq!(
            deliver_signed(&s, "pull_request", &closed(70, false)).await["data"]["handled"],
            "ignored"
        );

        github.lock().unwrap().pulls.get_mut(&61).unwrap()["state"] = json!("closed");
        assert_eq!(
            deliver_signed(&s, "pull_request", &closed(61, false)).await["data"]["handled"],
            "scheduled"
        );
        let op = started(&app, "tasks.cancel", task).await;
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        assert_eq!(status(task).await, "cancelled");
        assert!(merged_at(task).await.is_none());
        // Already closed: Orbit closes nothing.
        assert!(github.lock().unwrap().closed.is_empty());
        assert_eq!(operations("tasks.cancel").await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn late_feedback_and_checks_after_task_cancel_are_ignored() {
    let github = MockGitHub::default();
    let app = cancel_app(&github, Some(super::webhook::TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = published(&s, &github, 61).await;
        let op = cancel(&app, &s, task, Some(json!({"force": true}))).await;
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        requests(&github);

        let fix = json!({
            "action": "created", "sender": {"id": 91},
            "issue": {"number": 61, "pull_request": {"url": "https://api.github.com/repos/Acme/Probe-Project/pulls/61"}},
            "comment": {"id": 70, "user": {"id": 91}, "body": "/fix Handle an empty cart.",
                "html_url": "https://github.com/Acme/Probe-Project/pull/61#issuecomment-70"}
        });
        let review = json!({
            "action": "submitted", "pull_request": {"number": 61, "head": {"sha": HEAD}},
            "review": {"id": 71, "state": "changes_requested", "commit_id": HEAD, "user": {"id": 91},
                "body": "Handle an empty cart.", "html_url": "https://github.com/Acme/Probe-Project/pull/61#pullrequestreview-71"}
        });
        let check = json!({"action": "completed", "check_run": {
            "head_sha": HEAD, "conclusion": "failure", "id": 9, "name": "lint", "pull_requests": [{"number": 61}]
        }});
        let red = json!({"state": "failure", "sha": HEAD, "context": "test"});
        github.lock().unwrap().actions = vec![("lint", "completed", Some("failure"))];
        for (event, payload) in [
            ("issue_comment", fix),
            ("pull_request_review", review),
            ("check_run", check),
            ("status", red),
        ] {
            assert_eq!(
                deliver_signed(&s, event, &payload).await["data"]["handled"],
                "ignored",
                "{event}"
            );
        }
        crate::extensions::settle_background().await;
        assert!(operations("tasks.feedback_dispatch").await.is_empty());
        assert!(operations("tasks.pr_merge").await.is_empty());
        assert_eq!(status(task).await, "cancelled");
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["subtasks"], json!([]), "{shown}");
        assert!(github.lock().unwrap().queued.is_empty());
    })
    .await;
}

/// [`cancel_node_order`] on a node whose Conn Server cannot read the task checkout, so every cancel is held.
fn unreadable_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    if kind == rpc::kind::TASK_WORK {
        return Err(ActionError::coded(
            "conn.work_failed",
            "The work could not be read.",
        ));
    }
    cancel_node_order(kind, params)
}

/// The published draft of a task whose reviewer's accepted turn works on it, before any verdict or check of it.
async fn under_review(s: &TestState, github: &MockGitHub) -> (i64, i64) {
    let (task, instance) = published(s, github, 61).await;
    github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
    let turn = json!({"Agent": {"id": task, "candidate": HEAD, "nudged": false, "turn": {
        "Accepted": {"run_id": "review", "requests": [], "terminal": false}
    }}});
    for (statement, value) in [
        (
            "UPDATE task_workflows SET state = json_set(state, '$.step', json(?2)) WHERE task_id = ?1",
            turn.to_string(),
        ),
        (
            "DELETE FROM task_handoffs WHERE task_id = ?1 AND ?2 = ''",
            String::new(),
        ),
        (
            "UPDATE tasks SET status = ?2 WHERE id = ?1",
            "reviewing".to_owned(),
        ),
        (
            "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
             VALUES (?1, ?2, 61, 'https://github.com/acme/probe-project/pull/61', '2026-12-20 10:00:00+00:00')",
            HEAD.to_owned(),
        ),
    ] {
        db::sql(statement)
            .unwrap()
            .bind(task)
            .bind(value)
            .statement()
            .await
            .unwrap();
    }
    managed_draft(task, HEAD, DraftReview::Pending).await;
    (task, instance)
}

/// The `review`, `checks` and `pr` states `task:show` gives the only revision. The read sends GitHub nothing.
async fn stages(s: &TestState, github: &MockGitHub, task: i64) -> [String; 3] {
    requests(github);
    let (status, body) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(requests(github), Vec::<String>::new());
    let revisions = body["data"]["delivery_revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 1, "{body}");
    ["review", "checks", "pr"].map(|stage| {
        revisions[0]["stages"][stage]["state"]
            .as_str()
            .unwrap()
            .to_owned()
    })
}

async fn remembered() -> i64 {
    db::sql("SELECT count(*) FROM task_pull_state")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

async fn held(task: i64) {
    let reason = db::sql("SELECT attention_reason FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten();
    assert_eq!(reason.as_deref(), Some("unsaved_work"));
    assert_eq!(status(task).await, "reviewing");
}

/// An unreviewed draft closed on GitHub while its task's cancel is held: nothing was recorded for the pull request, and
/// still a read of the task waits for no review or check of it, though the reviewer's accepted turn is still saved. The
/// close arrives with its webhook, which starts the cancel that is held, or with the tick after an earlier hold.
#[tokio::test]
async fn a_closed_unreviewed_draft_waits_for_nothing_while_its_cancel_is_held() {
    for held_before in [false, true] {
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), unreadable_node_order, None);
        app.scope(async || {
            let s = state(&app).await;
            let (task, instance) = under_review(&s, &github).await;
            tick().await;
            crate::extensions::settle_background().await;
            assert_eq!(
                stages(&s, &github, task).await,
                ["active", "pending", "active"]
            );
            if held_before {
                let op = cancel(&app, &s, task, None).await;
                assert_eq!(op.status, db::Status::Failed, "{op:?}");
                held(task).await;
                // Its pull request is still open, so the review goes on.
                assert_eq!(
                    stages(&s, &github, task).await,
                    ["active", "pending", "active"]
                );
            }
            assert_eq!(remembered().await, 0);

            github.lock().unwrap().pulls.get_mut(&61).unwrap()["state"] = json!("closed");
            deliver_signed(&s, "pull_request", &closed(61, false)).await;
            if held_before {
                // The held cancel is left alone, and the tick reads the close.
                crate::extensions::settle_background().await;
                tick().await;
                crate::extensions::settle_background().await;
                assert_eq!(operations("tasks.cancel").await.len(), 1);
            } else {
                let op = started(&app, "tasks.cancel", task).await;
                assert_eq!(op.status, db::Status::Failed, "{op:?}");
            }
            held(task).await;
            assert!(instances::get(instance).await.unwrap().is_some());
            assert_eq!(
                stages(&s, &github, task).await,
                ["not_applicable", "not_applicable", "failed"]
            );

            // Reopened, the same review goes on.
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["state"] = json!("open");
            tick().await;
            crate::extensions::settle_background().await;
            assert_eq!(
                stages(&s, &github, task).await,
                ["active", "pending", "active"]
            );

            // Recorded results outlive another close.
            approve(task, HEAD).await;
            for statement in [
                "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 SELECT task_id, work_id, agent_id, 'delivery', 'delivery', commit_sha, '{}', created_at
                 FROM task_handoffs WHERE task_id = ?1",
                "INSERT INTO task_checks (task_id, work_id, handoff_id, kind, commit_sha, status, safe_summary, created_at)
                 SELECT task_id, work_id, id, 'command', commit_sha, 'passed', 's', created_at
                 FROM task_handoffs WHERE task_id = ?1 AND kind = 'delivery'",
            ] {
                db::sql(statement)
                    .unwrap()
                    .bind(task)
                    .statement()
                    .await
                    .unwrap();
            }
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["state"] = json!("closed");
            tick().await;
            crate::extensions::settle_background().await;
            assert_eq!(
                stages(&s, &github, task).await,
                ["passed", "passed", "failed"]
            );
        })
        .await;
    }
}
