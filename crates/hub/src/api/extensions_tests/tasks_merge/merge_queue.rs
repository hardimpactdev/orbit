//! Task admission with and without a merge queue on the base branch.

use super::base_updates::Remote;
use super::reconcile::{auto_merge_project, owner, standalone, tick};
use super::webhook::{accepted, admission_refusal, operations};
use super::*;

#[path = "eviction.rs"]
mod eviction;

const REFUSED: &str = "tasks.pr_merge.direct_merge_refused";

pub(super) fn enqueues(github: &MockGitHub) -> Vec<u64> {
    github.lock().unwrap().enqueues.clone()
}

pub(super) fn merges(github: &MockGitHub) -> Vec<(u64, String)> {
    github.lock().unwrap().merges.clone()
}

pub(super) async fn published(s: &TestState, github: &MockGitHub) -> i64 {
    let project = auto_merge_project(s).await;
    if db::get_node(BUILD_NODE).await.unwrap().is_none() {
        db::insert_node(BUILD_NODE, "10.44.0.42", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
    }
    super::webhook::build_node_online(s).await;
    let (task, _) = task(project, BRANCH, BUILD_NODE).await;
    publication(task, 61, HEAD).await;
    let mut pull = pull_json(61, BRANCH);
    pull["mergeable"] = json!(true);
    let mut github = github.lock().unwrap();
    github.pulls.insert(61, pull);
    github.no_merge_queue = true;
    task
}

pub(super) async fn tick_operation(app: &Application, task: i64) -> db::Operation {
    let before = operations("tasks.pr_merge").await;
    tick().await;
    let after = operations("tasks.pr_merge").await;
    assert_eq!(after.len(), before.len() + 1);
    let op = after
        .iter()
        .find(|op| !before.iter().any(|old| old.id == op.id))
        .unwrap();
    settled(app, op.id, task).await
}

#[tokio::test]
async fn an_available_queue_enqueues_once_and_never_merges_directly() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().no_merge_queue = false;
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        tick().await;
        assert_eq!(operations("tasks.pr_merge").await.len(), 1);
        assert_eq!(enqueues(&github), [61]);
        assert!(merges(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn without_a_queue_unknown_mergeability_waits_then_merges_the_reviewed_head_once() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = Value::Null;
        for _ in 0..2 {
            tick().await;
            assert_eq!(admission_refusal(&s, task).await, Value::Null);
            assert!(operations("tasks.pr_merge").await.is_empty());
            assert!(merges(&github).is_empty());
        }
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn retargeting_a_reviewed_head_to_release_blocks_automatic_and_manual_direct_merge() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["base"]["ref"] = json!("release");

        tick().await;
        assert!(operations("tasks.pr_merge").await.is_empty());
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.outside_task"
        );
        assert!(merges(&github).is_empty());

        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let op = run(&app, &*queue, task, 61).await;
        assert_eq!(
            op.error_code.as_deref(),
            Some("tasks.pr_merge.outside_task")
        );
        assert!(merges(&github).is_empty());
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn without_a_queue_red_ci_conflicts_and_unreviewed_pushes_never_merge() {
    for (red, mergeable, head) in [
        (true, true, HEAD),
        (false, false, HEAD),
        (false, true, MOVED),
    ] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            published(&s, &github).await;
            {
                let mut github = github.lock().unwrap();
                github.failing_ci = red;
                github.moved_green = true;
                let pull = github.pulls.get_mut(&61).unwrap();
                pull["mergeable"] = json!(mergeable);
                pull["head"]["sha"] = json!(head);
            }
            tick().await;
            assert!(operations("tasks.pr_merge").await.is_empty());
            assert!(merges(&github).is_empty());
            assert!(enqueues(&github).is_empty());
        })
        .await;
    }
}

#[tokio::test]
async fn without_a_queue_dependency_merge_squashes_only_the_first_ready_pull_request() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = group(&s, &github, None).await.map(|(task, _)| task);
        register(&app, &tasks).await.unwrap();
        {
            let mut github = github.lock().unwrap();
            github.no_merge_queue = true;
            for pull in github.pulls.values_mut() {
                pull["mergeable"] = json!(true);
            }
        }
        assert!(advance(&app, tasks[1]).await.is_none());
        github.lock().unwrap().actions = vec![(REQUIRED, "completed", Some("skipped"))];
        assert!(advance(&app, tasks[0]).await.is_none());
        no_writes(&github);
        github.lock().unwrap().actions.clear();
        let op = advance(&app, tasks[0]).await.unwrap();
        assert_eq!(op.status, db::Status::Succeeded);
        assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_405_holds_only_the_refused_head_across_ticks() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().merge_status = StatusCode::METHOD_NOT_ALLOWED;
        let op = tick_operation(&app, task).await;
        assert_eq!(op.error_code.as_deref(), Some(REFUSED));
        github.lock().unwrap().merge_status = StatusCode::OK;
        for _ in 0..2 {
            tick().await;
            assert_eq!(admission_refusal(&s, task).await, REFUSED);
            assert_eq!(operations("tasks.pr_merge").await.len(), 1);
            assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        }
        approve(task, MOVED).await;
        publication(task, 61, MOVED).await;
        {
            let mut github = github.lock().unwrap();
            github.moved_green = true;
            github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        }
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        assert_eq!(
            merges(&github),
            [(61, HEAD.to_owned()), (61, MOVED.to_owned())]
        );
    })
    .await;
}

#[tokio::test]
async fn a_409_or_server_error_records_no_refusal_and_leaves_no_hold() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        let mut results = Vec::new();
        for status in [StatusCode::CONFLICT, StatusCode::BAD_GATEWAY] {
            github.lock().unwrap().merge_status = status;
            let op = tick_operation(&app, task).await;
            assert_eq!(op.error_code.as_deref(), Some("tasks.pr_merge.github"));
            results.push(op.result);
            assert_eq!(admission_refusal(&s, task).await, Value::Null);
        }
        assert_eq!(
            results,
            [
                Some(json!({"mutation":"direct_merge","reason":"head_changed","status":409})),
                Some(json!({"mutation":"direct_merge","reason":"server_error","status":502})),
            ]
        );
        github.lock().unwrap().merge_status = StatusCode::OK;
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(
            merges(&github),
            [
                (61, HEAD.to_owned()),
                (61, HEAD.to_owned()),
                (61, HEAD.to_owned())
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn merge_transport_failure_leaves_the_head_eligible() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().break_merge_response = true;
        let op = tick_operation(&app, task).await;
        assert_eq!(op.error_code.as_deref(), Some("tasks.pr_merge.github"));
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        assert_eq!(
            op.result,
            Some(json!({"mutation":"direct_merge","reason":"transport"}))
        );
        github.lock().unwrap().break_merge_response = false;
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
    })
    .await;
}

#[tokio::test]
async fn queue_state_error_records_redacted_details_without_a_merge_or_hold() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().queue_reply = Some(json!({
            "data":{"node":{"headRefOid":HEAD,"mergeQueue":null,"mergeQueueEntry":null}},
            "errors":[{"type":"FORBIDDEN","message":format!("Queue hidden. Authorization: Bearer {TOKEN}")}]
        }));
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let op = run(&app, &*queue, task, 61).await;
        assert_eq!(op.error_code.as_deref(), Some("tasks.pr_merge.github"));
        no_writes(&github);
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        assert_eq!(op.result, Some(json!({
            "mutation":"queue_state", "reason":"queue_state_failed",
            "graphql_type":"FORBIDDEN", "graphql_message":"Queue hidden. Authorization: [REDACTED]"
        })));
        assert_operations_hold_none_of(&[TOKEN]).await;
        {
            let mut github = github.lock().unwrap();
            github.queue_reply = None;
            github.no_merge_queue = false;
        }
        assert_eq!(tick_operation(&app, task).await.status, db::Status::Succeeded);
        assert_eq!(enqueues(&github), [61]);
        assert!(merges(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn enqueue_refusal_records_only_bounded_redacted_diagnostics() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        {
            let mut github = github.lock().unwrap();
            github.no_merge_queue = false;
            github.enqueue_error = Some(json!({
                "type":"UNPROCESSABLE",
                "message":format!("Checks pending. {TOKEN} Authorization: Bearer private-key https://user:pass@example.com/ ghp_0123456789abcdef {}", "é".repeat(300)),
                "path":["private-path"]
            }));
        }
        let op = tick_operation(&app, task).await;
        assert_eq!(op.error_code.as_deref(), Some("tasks.pr_merge.github"));
        assert_eq!(op.error.as_deref(), Some("GitHub refused the merge queue mutation"));
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["needs_attention"], false, "{shown}");
        assert_eq!(shown["data"]["attention"], Value::Null, "{shown}");
        let result = op.result.unwrap();
        assert_eq!(result["mutation"], "enqueue");
        assert_eq!(result["reason"], "enqueue_refused");
        assert_eq!(result["graphql_type"], "UNPROCESSABLE");
        let message = result["graphql_message"].as_str().unwrap();
        assert!(message.starts_with("Checks pending."));
        assert_eq!(message.chars().count(), 256);
        assert_operations_hold_none_of(&[TOKEN, "private-key", "user:pass", "ghp_", "private-path"]).await;
        github.lock().unwrap().enqueue_error = None;
        assert_eq!(tick_operation(&app, task).await.status, db::Status::Succeeded);
        assert_eq!(enqueues(&github), [61, 61]);
        assert!(merges(&github).is_empty());
    })
    .await;
}

/// Pull request 70, which no task published, opened by `user` on a default branch without a merge queue. GitHub
/// confirms that it can be merged.
async fn standalone_without_a_queue(s: &TestState, github: &MockGitHub, user: Value) {
    auto_merge_project(s).await;
    let mut pull = standalone(70, user);
    pull["mergeable"] = json!(true);
    let mut github = github.lock().unwrap();
    github.pulls.insert(70, pull);
    github.no_merge_queue = true;
}

/// A signed delivery about pull request 70, then a tick. `scheduled` says whether the delivery itself merged it.
async fn delivered(s: &TestState, action: &str, scheduled: bool) {
    let payload = json!({"action": action, "pull_request": {"number": 70, "head": {"sha": HEAD}}});
    let handled = if scheduled { "scheduled" } else { "ignored" };
    accepted(s, "pull_request", &payload, handled).await;
    tick().await;
}

#[tokio::test]
async fn a_standalone_pull_request_merges_its_checked_head_once_without_a_queue() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        standalone_without_a_queue(&s, &github, owner()).await;
        // Unknown mergeability waits, and the tick finds GitHub's later answer without an event.
        github.lock().unwrap().pulls.get_mut(&70).unwrap()["mergeable"] = Value::Null;
        delivered(&s, "opened", false).await;
        no_writes(&github);
        github.lock().unwrap().pulls.get_mut(&70).unwrap()["mergeable"] = json!(true);
        tick().await;
        assert_eq!(merges(&github), [(70, HEAD.to_owned())]);
        delivered(&s, "synchronize", false).await;
        assert_eq!(merges(&github).len(), 1);
        assert!(enqueues(&github).is_empty());
        assert!(operations("tasks.pr_merge").await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_standalone_pull_request_is_only_enqueued_where_a_queue_exists() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        standalone_without_a_queue(&s, &github, owner()).await;
        github.lock().unwrap().no_merge_queue = false;
        delivered(&s, "opened", true).await;
        assert_eq!(enqueues(&github), [70]);
        assert!(merges(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn without_a_queue_a_standalone_app_pull_request_needs_a_trusted_approval_of_its_head() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        standalone_without_a_queue(&s, &github, app_bot()).await;
        let approval =
            |head: &str| json!([{"user": owner(), "state": "APPROVED", "commit_id": head}]);
        delivered(&s, "opened", false).await;
        github.lock().unwrap().reviews.insert(70, approval(MOVED));
        delivered(&s, "opened", false).await;
        no_writes(&github);
        github.lock().unwrap().reviews.insert(70, approval(HEAD));
        delivered(&s, "opened", true).await;
        assert_eq!(merges(&github), [(70, HEAD.to_owned())]);
    })
    .await;
}

#[tokio::test]
async fn without_a_queue_an_ineligible_standalone_pull_request_never_merges() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        standalone_without_a_queue(&s, &github, owner()).await;
        let eligible = github.lock().unwrap().pulls[&70].clone();
        for (pointer, value) in [
            ("/draft", json!(true)),
            ("/base/ref", json!("release")),
            ("/user", json!({"id": 19, "login": "alice", "type": "User"})),
            ("/mergeable", json!(false)),
            // Its commit status is still pending.
            ("/head/sha", json!(PENDING)),
        ] {
            let mut pull = eligible.clone();
            *pull.pointer_mut(pointer).unwrap() = value;
            github.lock().unwrap().pulls.insert(70, pull);
            delivered(&s, "opened", false).await;
            no_writes(&github);
        }
        github.lock().unwrap().pulls.insert(70, eligible);

        github.lock().unwrap().failing_ci = true;
        delivered(&s, "opened", false).await;
        no_writes(&github);
        {
            let mut github = github.lock().unwrap();
            github.failing_ci = false;
            github.check_page = Some(json!({"total_count": 0, "check_runs": []}));
            github.status_page = Some(json!({"sha": HEAD, "total_count": 0, "statuses": []}));
        }
        delivered(&s, "opened", false).await;
        no_writes(&github);
        {
            let mut github = github.lock().unwrap();
            github.check_page = None;
            github.status_page = None;
        }

        let auto_merge = async |value: &str| {
            let (status, body) = patch_project(&s, json!({"auto_merge": value})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        };
        auto_merge("off").await;
        delivered(&s, "opened", false).await;
        no_writes(&github);
        auto_merge("on").await;

        // Taken out of a queue by hand: the head is held until the pull request is reopened.
        accepted(
            &s,
            "pull_request",
            &json!({
                "action": "dequeued", "reason": "MANUAL",
                "pull_request": {"number": 70, "head": {"sha": HEAD}}
            }),
            "ignored",
        )
        .await;
        delivered(&s, "synchronize", false).await;
        no_writes(&github);

        // Nothing but those reasons kept it out.
        delivered(&s, "reopened", true).await;
        assert_eq!(merges(&github), [(70, HEAD.to_owned())]);
    })
    .await;
}

#[tokio::test]
async fn a_refused_standalone_merge_holds_only_that_head() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        standalone_without_a_queue(&s, &github, owner()).await;
        github.lock().unwrap().merge_status = StatusCode::METHOD_NOT_ALLOWED;
        delivered(&s, "opened", false).await;
        let reason: Option<String> =
            db::sql("SELECT dequeued_reason FROM task_pull_state WHERE pull_request = 70")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("DIRECT_MERGE_REFUSED"));
        github.lock().unwrap().merge_status = StatusCode::OK;
        delivered(&s, "synchronize", false).await;
        assert_eq!(merges(&github), [(70, HEAD.to_owned())]);
        {
            let mut github = github.lock().unwrap();
            github.moved_green = true;
            github.pulls.get_mut(&70).unwrap()["head"]["sha"] = json!(MOVED);
        }
        delivered(&s, "synchronize", true).await;
        assert_eq!(
            merges(&github),
            [(70, HEAD.to_owned()), (70, MOVED.to_owned())]
        );
    })
    .await;
}

#[tokio::test]
async fn manual_pr_merge_squashes_the_reviewed_head_without_a_queue() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let op = run(&app, &*queue, task, 61).await;
        assert_eq!(op.status, db::Status::Succeeded);
        assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_manual_405_holds_the_head_on_the_next_manual_attempt() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        github.lock().unwrap().merge_status = StatusCode::METHOD_NOT_ALLOWED;
        for _ in 0..2 {
            let op = run(&app, &*queue, task, 61).await;
            assert_eq!(op.error_code.as_deref(), Some(REFUSED));
            github.lock().unwrap().merge_status = StatusCode::OK;
            assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        }
    })
    .await;
}

pub(super) fn no_writes(github: &MockGitHub) {
    let calls = github.lock().unwrap();
    assert!(calls.enqueues.is_empty(), "{:?}", calls.enqueues);
    assert!(calls.merges.is_empty(), "{:?}", calls.merges);
    assert_eq!(calls.ready_calls, 0);
}

/// Exercise both callers on the same live PR. An incomplete read fails the automatic pass
/// without recording a decision, while the explicit Operation reports the GitHub error. Orbit's unread policy fails the
/// pass too, and is recorded.
async fn denied(app: &Application, github: &MockGitHub, task: i64, code: &str) {
    let queue = app.resolve::<dyn TaskMergeQueue>().await;
    let before = operations("tasks.pr_merge").await.len();
    let result = queue.task_published(task).await;
    if code == "tasks.pr_merge.github" {
        assert_eq!(result.unwrap_err().code, code);
    } else {
        if code == UNREAD {
            assert_eq!(result.unwrap_err().code, code);
        } else {
            result.unwrap();
        }
        assert_eq!(admission_refusal(&state(app).await, task).await, code);
    }
    assert_eq!(operations("tasks.pr_merge").await.len(), before);
    let op = run(app, &*queue, task, 61).await;
    assert_eq!(op.error_code.as_deref(), Some(code));
    no_writes(github);
}

async fn orbit_repository(github: &MockGitHub) {
    db::sql("UPDATE projects SET repository_identity = 'github.com/hardimpactdev/orbit' WHERE slug = 'probe-project'")
        .unwrap().statement().await.unwrap();
    for pull in github.lock().unwrap().pulls.values_mut() {
        for branch in ["base", "head"] {
            pull[branch]["repo"]["full_name"] = json!("HardImpactDev/Orbit");
        }
    }
}

const REQUIRED: &str = "Required checks";
const PASS: ActionsRun = (REQUIRED, "completed", Some("success"));
const CI: &str = "tasks.pr_merge.ci_not_green";
const UNREAD: &str = "tasks.pr_merge.orbit_policy_unread";
const UNREAD_CAUSE: &str = "Rules of main could not be read";

#[tokio::test]
async fn orbit_waits_for_its_actions_aggregate_on_both_merge_paths() {
    for direct in [false, true] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            let task = published(&s, &github).await;
            orbit_repository(&github).await;
            github.lock().unwrap().no_merge_queue = direct;

            // Both the auxiliary build and a commit status already succeeded.
            for aggregate in [
                None,
                Some((REQUIRED, "in_progress", None)),
                Some((REQUIRED, "completed", Some("neutral"))),
                Some((REQUIRED, "completed", Some("skipped"))),
                Some((REQUIRED, "completed", Some("failure"))),
            ] {
                github.lock().unwrap().actions = aggregate.into_iter().collect();
                denied(&app, &github, task, CI).await;
            }
            {
                let mut gh = github.lock().unwrap();
                gh.actions.clear();
                gh.check_page = Some(json!({"total_count": 1, "check_runs": [{
                    "head_sha": HEAD, "name": REQUIRED, "status": "completed", "conclusion": "success",
                    "app": {"id": 42, "slug": "github-actions"}
                }]}));
            }
            denied(&app, &github, task, CI).await;
            {
                let mut gh = github.lock().unwrap();
                gh.check_page = None;
                gh.status_page = Some(json!({"sha": HEAD, "total_count": 1, "statuses": [
                    {"context": REQUIRED, "state": "success"}
                ]}));
            }
            denied(&app, &github, task, CI).await;
            {
                let mut gh = github.lock().unwrap();
                gh.status_page = None;
                gh.actions = vec![PASS, ("proofs-spike", "in_progress", None), ("traffic", "completed", Some("failure"))];
            }
            let reads = github.lock().unwrap().ci_reads;
            if direct {
                // Without its queue even a green head never merges, and no Operation starts.
                denied(&app, &github, task, "tasks.pr_merge.orbit_queue").await;
            } else {
                assert_eq!(tick_operation(&app, task).await.status, db::Status::Succeeded);
                // The checks before the Operation reused this pass's runs and statuses. Right before the queue request
                // they were read once more.
                assert_eq!(github.lock().unwrap().ci_reads, reads + 4);
                tick().await;
                assert_eq!(enqueues(&github), [61]);
                assert!(merges(&github).is_empty());
            }
        }).await;
    }
}

#[tokio::test]
async fn admission_discards_cached_green_after_a_push_and_refuses_incomplete_reads() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        for head in [MOVED, PENDING] {
            {
                let mut gh = github.lock().unwrap();
                gh.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(HEAD);
                gh.push_after_checks = Some(head);
                gh.ci_reads = 0;
            }
            tick().await;
            // MOVED has no review. PENDING has a review and needs its own CI read.
            let (code, reads) = if head == MOVED {
                ("tasks.pr_merge.review_required", 2)
            } else {
                (CI, 4)
            };
            assert_eq!(admission_refusal(&s, task).await, code);
            assert_eq!(github.lock().unwrap().ci_reads, reads);
            no_writes(&github);
        }
        // The first pass of HEAD is already stored. No current evidence can be inferred from it.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(HEAD);
        let error = "tasks.pr_merge.github";
        github.lock().unwrap().check_page = Some(json!({"total_count": 1, "check_runs": []}));
        denied(&app, &github, task, error).await;
        github.lock().unwrap().check_page = None;
        for page in [
            json!({"sha": HEAD, "total_count": 1, "statuses": []}),
            json!({"sha": MOVED, "total_count": 0, "statuses": []}),
        ] {
            github.lock().unwrap().status_page = Some(page);
            denied(&app, &github, task, error).await;
        }
        github.lock().unwrap().status_page = None;
        for reply in [
            json!({"errors": [{"message": "queue unavailable"}]}),
            json!({"data": {"node": {"headRefOid": HEAD, "mergeQueueEntry": null}}}),
            json!({"data": {"node": {"headRefOid": MOVED, "mergeQueue": null, "mergeQueueEntry": null}}}),
            json!({"data": {"node": {"headRefOid": MOVED, "mergeQueue": {"id": "Q"}, "mergeQueueEntry": null}}}),
        ] {
            github.lock().unwrap().queue_reply = Some(reply);
            denied(&app, &github, task, error).await;
        }
    }).await;
}

#[tokio::test]
async fn only_the_latest_independent_approval_counts_and_pending_feedback_blocks_it() {
    for direct in [false, true] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            let task = published(&s, &github).await;
            let review = "tasks.pr_merge.review_required";
            {
                let mut gh = github.lock().unwrap();
                gh.no_merge_queue = direct;
                gh.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
            }
            denied(&app, &github, task, "tasks.pr_merge.not_ready").await;
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(false);
            db::sql("UPDATE task_agents SET role = 'implementer' WHERE task_id = ?1")
                .unwrap().bind(task).statement().await.unwrap();
            denied(&app, &github, task, review).await;
            db::sql("UPDATE task_agents SET role = 'reviewer' WHERE task_id = ?1")
                .unwrap().bind(task).statement().await.unwrap();
            db::sql("INSERT INTO task_feedback_fixups (task_id, source) VALUES (?1, 'review:17')")
                .unwrap().bind(task).statement().await.unwrap();
            denied(&app, &github, task, review).await;
            db::sql("UPDATE task_feedback_fixups SET completed_at = ?2 WHERE task_id = ?1")
                .unwrap().bind(task).bind(db::ts(Utc::now())).statement().await.unwrap();
            db::sql("INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 VALUES (?1, ?1, ?1, 'later', 'review', ?2, ?3, ?4)")
                .unwrap().bind(task).bind(HEAD).bind(json!({
                    "verdict": "changes_requested", "commit": HEAD,
                    "blocking_findings": [{"category": "regression", "description": "Fix the build"}]
                }).to_string()).bind(db::ts(Utc::now())).statement().await.unwrap();
            denied(&app, &github, task, review).await;
        }).await;
    }
}

#[tokio::test]
async fn a_reviewed_fix_updates_the_same_pr_despite_the_prior_ci_hold_and_never_promotes_a_draft() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let project = auto_merge_project(&s).await;
        let (task, instance) = task(project, BRANCH, SERVING_NODE).await;
        instances::set_container(instance, "task", "10.44.0.42", BRANCH, BASE, Utc::now())
            .await
            .unwrap();
        publication(task, 61, HEAD).await;
        let mut pull = pull_json(61, BRANCH);
        pull["mergeable"] = json!(true);
        pull["html_url"] = json!("https://github.com/acme/probe-project/pull/61");
        github.lock().unwrap().pulls.insert(61, pull);
        accepted(
            &s,
            "pull_request",
            &json!({
                "action": "dequeued", "reason": "CI_FAILURE",
                "pull_request": {"number": 61, "head": {"sha": HEAD}}
            }),
            "ignored",
        )
        .await;
        denied(&app, &github, task, "tasks.pr_merge.failed_check").await;
        github.lock().unwrap().no_merge_queue = true;
        denied(&app, &github, task, "tasks.pr_merge.failed_check").await;

        approve(task, MOVED).await;
        // The push has landed. Exercise the Hub's publication step for both draft and ready PRs.
        let host = app.resolve::<dyn Host>().await;
        for draft in [true, false] {
            let reads = {
                let mut gh = github.lock().unwrap();
                let pull = gh.pulls.get_mut(&61).unwrap();
                pull["head"]["sha"] = json!(MOVED);
                pull["draft"] = json!(draft);
                pull["title"] = json!("Edited on GitHub");
                pull["body"] = json!("Previous review");
                gh.ci_reads
            };
            let updated = host
                .ready_task_pull_request(
                    instance,
                    orbit_extension::ReviewedPullRequest {
                        draft: false,
                        preserve_body: false,
                        commit: orbit_proto::instance_check::Commit::parse(MOVED).unwrap(),
                        title: "Ready".into(),
                        body: "Reviewed".into(),
                        pull_request: Some(61),
                    },
                )
                .await
                .unwrap()
                .pull_request;
            assert_eq!(updated.number, 61);
            assert_eq!(updated.commit.as_str(), MOVED);
            {
                let gh = github.lock().unwrap();
                assert_eq!(
                    (&gh.pulls[&61]["title"], &gh.pulls[&61]["body"]),
                    (&json!("Edited on GitHub"), &json!("Reviewed"))
                );
            }
            assert_eq!(github.lock().unwrap().ci_reads, reads);
            publication(task, updated.number, updated.commit.as_str()).await;
            denied(
                &app,
                &github,
                task,
                if draft {
                    "tasks.pr_merge.not_ready"
                } else {
                    CI
                },
            )
            .await;
        }
        assert_eq!(
            requests(&github)
                .iter()
                .filter(|line| line.starts_with("PATCH "))
                .count(),
            2
        );
        github.lock().unwrap().moved_green = true;
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(merges(&github), [(61, MOVED.to_owned())]);
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn managed_draft_requires_all_objectives_and_the_live_head_even_with_auto_merge_off() {
    let github = MockGitHub::default();
    let app = merge_app_with(
        Arc::clone(&github),
        webhook::red_ci_node_order,
        Some(webhook::TRUSTED),
    );
    app.scope(async || {
        let s = state(&app).await;
        let task = webhook::red_ci_task(&s, &github).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        managed_draft(task, HEAD, DraftReview::Received).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
        db::sql(
            "UPDATE task_handoffs
            SET receipt=json_remove(receipt,'$.objective_evidence')
            WHERE task_id=?1 AND commit_sha=?2",
        )
        .unwrap()
        .bind(task)
        .bind(HEAD)
        .statement()
        .await
        .unwrap();
        tick().await;
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        db::sql(
            "UPDATE task_handoffs
            SET receipt=json_set(receipt,'$.objective_evidence',json(?3))
            WHERE task_id=?1 AND commit_sha=?2",
        )
        .unwrap()
        .bind(task)
        .bind(HEAD)
        .bind(json!([{"id":"tests","evidence":"Verified checkout"}]).to_string())
        .statement()
        .await
        .unwrap();
        github.lock().unwrap().push_after_checks = Some(MOVED);
        tick().await;
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(HEAD);
        tick().await;
        crate::extensions::settle_background().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (_, body) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            if body["data"]["status"] == "completed" {
                assert_eq!(body["data"]["merged_at"], Value::Null, "{body}");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "auto_merge: off task never completed after draft promotion: {body}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let gh = github.lock().unwrap();
        assert_eq!(gh.ready_calls, 1);
        assert_eq!(gh.pulls[&61]["draft"], false);
        assert!(gh.enqueues.is_empty() && gh.merges.is_empty());
    })
    .await;
}

#[tokio::test]
async fn hosted_evidence_requires_the_current_attempt_job_and_head() {
    use orbit_proto::instance_check::Commit;
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let project = auto_merge_project(&s).await;
        github.lock().unwrap().logs.insert(
            "verify",
            Ok("GITHUB_TOKEN=ghs_syntheticprivatevalue\nverification passed".into()),
        );
        let host = app.resolve::<dyn Host>().await;
        let evidence = |head: &str, job, run, required| {
            host.github_review_evidence(
                project,
                1,
                Commit::parse(head).unwrap(),
                vec![orbit_extension::ActionCheck {
                    run,
                    required,
                    job,
                    conclusion: "success".into(),
                }],
            )
        };
        let read = |head: &str, job| evidence(head, job, 7, false);
        assert!(evidence(MOVED, JOB, 8, false).await.is_err());
        assert!(evidence(MOVED, JOB + 1, 8, true).await.is_err());
        let selected = evidence(MOVED, JOB, 8, true).await.unwrap();
        assert!(selected.contains("verify") && !selected.contains("optional"));
        assert!(read(HEAD, JOB).await.is_err());
        assert!(read(MOVED, JOB + 1).await.is_err());
        let report = read(MOVED, JOB).await.unwrap();
        assert!(report.contains("attempt 1") && report.contains("verification passed"));
        assert!(!report.contains("syntheticprivatevalue"));
        for status in [404, 410] {
            github.lock().unwrap().logs.insert("verify", Err(status));
            let report = read(MOVED, JOB).await.unwrap();
            assert!(report.contains("Success") && report.contains("log unavailable"));
        }
        for status in [401, 403, 429, 500] {
            github.lock().unwrap().logs.insert("verify", Err(status));
            assert!(read(MOVED, JOB).await.is_err(), "HTTP {status}");
        }
    })
    .await;
}

#[tokio::test]
async fn in_flight_ci_joins_the_live_review_and_respects_a_later_human_draft_hold() {
    use tokio::sync::Notify;
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = webhook::red_ci_task(&s, &github).await;
        managed_draft(task, HEAD, DraftReview::Pending).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        // Two callbacks start before review finishes. Only the first to return
        // may mark the PR Ready, even after a human converts it back to draft.
        let pause = || {
            let started = Arc::new(Notify::new());
            let resume = Arc::new(Notify::new());
            github.lock().unwrap().pause_checks = Some((started.clone(), resume.clone()));
            (started, resume)
        };
        let (started, resume) = pause();
        tokio::time::timeout(Duration::from_secs(10), async {
            let (late, ()) = tokio::join!(queue.task_published(task), async {
                started.notified().await;
                let (second, finish) = pause();
                let (first, ()) = tokio::join!(queue.task_published(task), async {
                    second.notified().await;
                    managed_draft(task, HEAD, DraftReview::Received).await;
                    finish.notify_one();
                });
                first.unwrap();
                assert_eq!(github.lock().unwrap().ready_calls, 1, "no tick required");
                github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
                resume.notify_one();
            });
            late.unwrap();
        })
        .await
        .unwrap();
        let gh = github.lock().unwrap();
        assert_eq!(gh.ready_calls, 1);
        assert_eq!(gh.pulls[&61]["draft"], true);
    })
    .await;
}

/// A direct merge GitHub refuses is the task's problem at once, until a new head.
#[tokio::test]
async fn a_refused_direct_merge_is_a_problem_until_a_new_head() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        let path = format!("/api/v1/tasks/{task}");
        let problem =
            async || call(&s, Method::GET, &path, None).await.1["data"]["problem"].clone();
        assert_eq!(problem().await, Value::Null);
        github.lock().unwrap().merge_status = StatusCode::METHOD_NOT_ALLOWED;
        tick_operation(&app, task).await;
        let refused = problem().await;
        assert_eq!(refused["cause"], "GitHub refused the merge", "{refused}");
        assert!(
            refused["explanation"].as_str().unwrap().contains("by hand"),
            "{refused}"
        );
        // The next tick finds the same hold.
        tick().await;
        assert_eq!(problem().await, refused);
        publication(task, 61, MOVED).await;
        assert_eq!(problem().await, Value::Null);
    })
    .await;
}

/// A carried approval admits only its exact published head, and only on that head's own green CI. Every hold that keeps a
/// reviewed head out keeps this one out too, for a manual and an automatic admission.
#[tokio::test]
async fn carried_review_requires_current_ci() {
    for has_queue in [false, true] {
        let remote = Remote::new();
        let github = MockGitHub::default();
        let app = merge_app_on(
            Arc::clone(&github),
            node_order,
            None,
            Some(remote.path().to_owned()),
        );
        app.scope(async || {
            let s = state(&app).await;
            let task = base_updates::approved(&s, &github, &remote).await;
            let head = remote.merge();
            // CI passed on the approved head, and has not finished on its update.
            github.lock().unwrap().known.insert(remote.approved, "success");
            base_updates::show(&github, head, "pending");
            github.lock().unwrap().no_merge_queue = !has_queue;

            tick().await;
            assert_eq!(base_updates::carries(task).await, [(head.to_owned(), "merge".to_owned())]);
            assert_eq!(admission_refusal(&s, task).await, CI);
            assert!(operations("tasks.pr_merge").await.is_empty());
            denied(&app, &github, task, CI).await;
            // Red CI refuses a manual admission; a tick would start a repair round, as on any published head.
            base_updates::show(&github, head, "failure");
            let queue = app.resolve::<dyn TaskMergeQueue>().await;
            assert_eq!(run(&app, &*queue, task, 61).await.error_code.as_deref(), Some(CI));
            no_writes(&github);

            // Green now, and each of the other gates still holds on its own.
            base_updates::show(&github, head, "success");
            base_updates::show(&github, remote.approved, "success");
            denied(&app, &github, task, "tasks.pr_merge.review_required").await;
            base_updates::show(&github, head, "success");
            let set = |query: &'static str| async move {
                db::sql(query).unwrap().bind(task).statement().await.unwrap();
            };
            for (hold, release) in [
                (
                    "UPDATE tasks SET objectives = json_set(objectives, '$[0].title', 'Other') WHERE id = ?1",
                    "UPDATE tasks SET objectives = json_set(objectives, '$[0].title', 'Verify') WHERE id = ?1",
                ),
                (
                    "UPDATE task_approval_carries SET pull_request = 62 WHERE task_id = ?1",
                    "UPDATE task_approval_carries SET pull_request = 61 WHERE task_id = ?1",
                ),
                (
                    "UPDATE tasks SET attention_reason = 'agent_question', attention_since = created_at WHERE id = ?1",
                    "UPDATE tasks SET attention_reason = NULL, attention_since = NULL WHERE id = ?1",
                ),
                (
                    "INSERT INTO task_feedback_fixups (task_id, source) VALUES (?1, 'review:17')",
                    "DELETE FROM task_feedback_fixups WHERE task_id = ?1",
                ),
                (
                    "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                     SELECT task_id, work_id, agent_id, 'later', kind, 'later',
                         json_object('verdict', 'changes_requested'), created_at
                     FROM task_handoffs WHERE task_id = ?1 LIMIT 1",
                    "DELETE FROM task_handoffs WHERE task_id = ?1 AND run_id = 'later'",
                ),
            ] {
                set(hold).await;
                denied(&app, &github, task, "tasks.pr_merge.review_required").await;
                set(release).await;
            }
            // Someone retargets the pull request. The update was proven against main, so the same green head is no
            // approved one for release, whether or not that branch has a queue.
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["base"]["ref"] = json!("release");
            denied(&app, &github, task, "tasks.pr_merge.review_required").await;
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["base"]["ref"] = json!("main");
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
            denied(&app, &github, task, "tasks.pr_merge.not_ready").await;
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(false);
            db::sql("INSERT INTO task_pull_state (project_id, pull_request, dequeued_sha, dequeued_reason)
                     SELECT project_id, 61, ?2, 'MANUAL' FROM tasks WHERE id = ?1
                     ON CONFLICT DO UPDATE SET dequeued_sha = excluded.dequeued_sha, dequeued_reason = 'MANUAL'")
                .unwrap().bind(task).bind(head).statement().await.unwrap();
            denied(&app, &github, task, "tasks.pr_merge.manually_dequeued").await;
            set("UPDATE task_pull_state SET dequeued_sha = NULL, dequeued_reason = NULL WHERE ?1").await;

            // Nothing holds it: one admission of exactly that head.
            // The refused attempts above fill the page of listed Operations, so the newest one is the admission.
            let refused = operations("tasks.pr_merge").await[0].id;
            tick().await;
            let admitted = operations("tasks.pr_merge").await[0].id;
            assert_ne!(admitted, refused);
            assert_eq!(settled(&app, admitted, task).await.status, db::Status::Succeeded);
            if has_queue {
                tick().await;
                assert_eq!(enqueues(&github), [61]);
                assert!(merges(&github).is_empty());
            } else {
                assert_eq!(merges(&github), [(61, head.to_owned())]);
                assert!(enqueues(&github).is_empty());
            }
            assert!(s.bus.agent().unwrap().runs().iter().all(|run| run.kind != rpc::kind::TASK_TURN));
        })
        .await;
    }
}

/// A pull request that is Ready already goes straight to admission, so the shared gate verifies hosted CI there too.
#[tokio::test]
async fn carried_ready_head_needs_verified_hosted_ci_for_admission() {
    let remote = Remote::new();
    let github = MockGitHub::default();
    let app = merge_app_on(
        Arc::clone(&github),
        node_order,
        None,
        Some(remote.path().to_owned()),
    );
    app.scope(async || {
        let s = state(&app).await;
        let task = base_updates::approved(&s, &github, &remote).await;
        base_updates::needs_hosted_ci(task, &remote).await;
        let head = remote.rebase();
        // Another provider fails before Actions reports: no repair round starts on it.
        base_updates::show(&github, head, "failure");
        denied(&app, &github, task, CI).await;
        assert_eq!(
            base_updates::standing(task).await,
            (head.to_owned(), head.to_owned())
        );
        base_updates::show(&github, head, "success");
        // Every check and status is green, and none is an Actions job.
        denied(&app, &github, task, CI).await;
        assert_eq!(base_updates::hosted(task).await.as_deref(), Some("pending"));
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![("verify", "completed", Some("success"))];
            gh.logs.insert("verify", Ok("verified".into()));
            gh.run_head = Some(head);
        }
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(
            base_updates::hosted(task).await.as_deref(),
            Some("verified")
        );
        assert_eq!(merges(&github), [(61, head.to_owned())]);
    })
    .await;
}

/// "Update branch" while Orbit asks about the old head's CI moves the approval as ever, and the new head's checks answer
/// the question. A held repeat still needs its repair documented, and the delivery the update proves unchanged does that.
#[tokio::test]
async fn updating_the_branch_answers_a_ci_question_and_keeps_a_documented_repair() {
    let remote = Remote::new();
    let github = MockGitHub::default();
    let app = merge_app_on(
        Arc::clone(&github),
        node_order,
        None,
        Some(remote.path().to_owned()),
    );
    app.scope(async || {
        let s = state(&app).await;
        let task = base_updates::approved(&s, &github, &remote).await;
        db::sql(
            "INSERT INTO task_ci_retries (project_id, pull_request, head_sha, task_id, run_id, attempt, state,
                 signatures, evidence, repeat_head_sha, repeat_handoff_id, claimed_at, updated_at)
             SELECT project_id, 61, ?2, id, 5, 1, 'held', '[]', 'evidence', ?2,
                 (SELECT MAX(id) FROM task_handoffs), ?3, ?3 FROM tasks WHERE id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(PENDING)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
        db::sql(
            "UPDATE tasks SET attention_reason = 'check_failed', attention_since = created_at,
                 attention_message = 'Hosted CI needs a person: odd failure on ' || ?2 WHERE id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(remote.approved)
        .statement()
        .await
        .unwrap();

        let head = remote.merge();
        base_updates::show(&github, head, "success");
        denied(&app, &github, task, "tasks.pr_merge.ci_repeated_failure").await;
        assert_eq!(
            base_updates::standing(task).await,
            (head.to_owned(), head.to_owned())
        );
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        let asked = shown["data"]["attention"]["message"].as_str().unwrap();
        let name = format!("ci-repeat-{}", &PENDING[..12]);
        assert!(asked.contains(&name) && !asked.contains("odd failure"), "{asked}");

        db::sql(
            "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
             VALUES (?1, ?1, ?1, 'repair', 'delivery', ?2, ?3, ?4)",
        )
        .unwrap()
        .bind(task)
        .bind(remote.approved)
        .bind(json!({"verification_summary": format!("{name}: waited for the port")}).to_string())
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(merges(&github), [(61, head.to_owned())]);
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["attention"], Value::Null, "{shown}");
    })
    .await;
}

/// A permanent GraphQL `UNPROCESSABLE` refusal on `enqueuePullRequest` (such as missing GitHub App
/// `workflows` permission) immediately records `last_admission_refusal`, flags `needs_attention`
/// with the redacted GitHub error reason, holds the head so later ticks stop retrying, and clears
/// once a new approved green commit is pushed.
#[tokio::test]
async fn permanent_enqueue_refusal_records_refusal_flags_needs_attention_and_stops_retrying() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        {
            let mut gh = github.lock().unwrap();
            gh.no_merge_queue = false;
            gh.enqueue_error = Some(json!({
                "type": "UNPROCESSABLE",
                "message": "Pull request refusing to allow a GitHub App to create or update workflow .github/workflows/ci.yml without workflows permission"
            }));
        }
        let op = tick_operation(&app, task).await;
        assert_eq!(op.error_code.as_deref(), Some("tasks.pr_merge.enqueue_refused"));
        let result = op.result.unwrap();
        assert_eq!(result["mutation"], "enqueue");
        assert_eq!(result["reason"], "enqueue_refused");
        assert_eq!(result["graphql_type"], "UNPROCESSABLE");
        assert!(
            result["graphql_message"]
                .as_str()
                .unwrap()
                .contains("without workflows permission"),
            "{result}"
        );
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.enqueue_refused"
        );
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["needs_attention"], true, "{shown}");
        assert_eq!(shown["data"]["attention"]["reason"], "merge_refused", "{shown}");
        let msg = shown["data"]["attention"]["message"].as_str().unwrap();
        assert!(msg.contains("without workflows permission"), "{msg}");
        assert!(msg.contains("#61"), "{msg}");
        assert_eq!(shown["data"]["problem"]["cause"], "GitHub refused the merge", "{shown}");

        // Later ticks do NOT loop endlessly retrying the permanent refusal on the same head.
        for _ in 0..2 {
            tick().await;
            assert_eq!(enqueues(&github), [61]);
            assert_eq!(operations("tasks.pr_merge").await.len(), 1);
            assert_eq!(
                admission_refusal(&s, task).await,
                "tasks.pr_merge.enqueue_refused"
            );
            let (_, again) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            assert_eq!(again["data"]["needs_attention"], true, "{again}");
            assert_eq!(again["data"]["attention"]["reason"], "merge_refused", "{again}");
        }

        // Pushing a new approved green commit clears the hold and attention and enqueues cleanly.
        approve(task, MOVED).await;
        publication(task, 61, MOVED).await;
        {
            let mut gh = github.lock().unwrap();
            gh.enqueue_error = None;
            gh.moved_green = true;
            gh.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        }
        assert_eq!(tick_operation(&app, task).await.status, db::Status::Succeeded);
        assert_eq!(enqueues(&github), [61, 61]);
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        let (_, recovered) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(recovered["data"]["needs_attention"], false, "{recovered}");
        assert_eq!(recovered["data"]["attention"], Value::Null, "{recovered}");
    })
    .await;
}

#[tokio::test]
async fn queue_reentry_clears_a_permanent_enqueue_refusal_and_its_attention() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        {
            let mut gh = github.lock().unwrap();
            gh.no_merge_queue = false;
            gh.enqueue_error = Some(json!({"type":"FORBIDDEN", "message":"Denied"}));
        }
        let op = tick_operation(&app, task).await;
        assert_eq!(
            op.error_code.as_deref(),
            Some("tasks.pr_merge.enqueue_refused")
        );
        let event = json!({"action":"enqueued","pull_request":{"number":61,"head":{"sha":HEAD}}});
        accepted(&s, "pull_request", &event, "ignored").await;
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.enqueue_refused"
        );
        github.lock().unwrap().queued.push(61);
        accepted(&s, "pull_request", &event, "ignored").await;
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["needs_attention"], false, "{shown}");
        assert_eq!(enqueues(&github), [61]);
    })
    .await;
}

#[tokio::test]
async fn delayed_enqueued_event_does_not_auto_enqueue_before_dequeue_arrives() {
    // Task PR: green and currently out of queue with no hold recorded yet (human dequeued,
    // `dequeued` webhook delayed). A delayed `enqueued` event must never auto-re-enqueue it.
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let _task = published(&s, &github).await;
        github.lock().unwrap().no_merge_queue = false;
        let event = json!({"action":"enqueued","pull_request":{"number":61,"head":{"sha":HEAD}}});
        accepted(&s, "pull_request", &event, "ignored").await;
        assert!(enqueues(&github).is_empty(), "{:?}", enqueues(&github));
    })
    .await;

    // Standalone PR: same invariant on a non-Orbit repository.
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        standalone_without_a_queue(&s, &github, owner()).await;
        github.lock().unwrap().no_merge_queue = false;
        let event = json!({"action":"enqueued","pull_request":{"number":70,"head":{"sha":HEAD}}});
        accepted(&s, "pull_request", &event, "ignored").await;
        assert!(enqueues(&github).is_empty(), "{:?}", enqueues(&github));
    })
    .await;
}

#[tokio::test]
async fn standalone_reconcile_records_concurrent_dequeue_during_ci_read_without_reenqueue() {
    use tokio::sync::Notify;

    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        standalone_without_a_queue(&s, &github, owner()).await;
        let (started, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        {
            let mut gh = github.lock().unwrap();
            gh.no_merge_queue = false;
            gh.pause_checks = Some((started.clone(), resume.clone()));
        }
        let opened = json!({"action":"opened","pull_request":{"number":70,"head":{"sha":HEAD}}});
        let dequeued = json!({
            "action": "dequeued",
            "reason": "MANUAL",
            "pull_request": {"number": 70, "head": {"sha": HEAD}}
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            let dequeue_go = Arc::new(Notify::new());
            let dq_go = dequeue_go.clone();
            tokio::join!(
                super::webhook::deliver_signed(&s, "pull_request", &opened),
                async {
                    dq_go.notified().await;
                    super::webhook::deliver_signed(&s, "pull_request", &dequeued).await;
                },
                async {
                    started.notified().await;
                    dequeue_go.notify_one();
                    // Wait until `record(Dequeued)` commits MANUAL while the slow CI read is still paused.
                    loop {
                        let reason = db::sql(
                            "SELECT dequeued_reason FROM task_pull_state WHERE pull_request = 70",
                        )
                        .unwrap()
                        .scalar::<String>()
                        .await
                        .unwrap();
                        if reason.as_deref() == Some("MANUAL") {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    resume.notify_one();
                }
            );
        })
        .await
        .unwrap();
        assert!(
            enqueues(&github).is_empty(),
            "concurrent manual dequeue during standalone CI read must prevent re-enqueue: {:?}",
            enqueues(&github)
        );
        let reason = db::sql("SELECT dequeued_reason FROM task_pull_state WHERE pull_request = 70")
            .unwrap()
            .scalar::<String>()
            .await
            .unwrap();
        assert_eq!(reason.as_deref(), Some("MANUAL"));
    })
    .await;
}

/// Standalone trusted-author pull requests record a permanent enqueue refusal hold instead of
/// failing the post-error reread with `outside_author`, so repeated ticks issue only one enqueue.
#[tokio::test]
async fn standalone_trusted_author_permanent_enqueue_refusal_holds_the_head_after_one_attempt() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        standalone_without_a_queue(&s, &github, owner()).await;
        {
            let mut gh = github.lock().unwrap();
            gh.no_merge_queue = false;
            gh.enqueue_error = Some(json!({
                "type": "UNPROCESSABLE",
                "message": "Pull request refusing to allow a GitHub App to create or update workflow .github/workflows/ci.yml without workflows permission"
            }));
        }
        delivered(&s, "opened", false).await;
        assert_eq!(enqueues(&github), [70]);

        // Repeated ticks must not retry the permanently refused head.
        for _ in 0..3 {
            tick().await;
            assert_eq!(enqueues(&github), [70]);
        }
        assert!(merges(&github).is_empty());
        assert!(operations("tasks.pr_merge").await.is_empty());
    })
    .await;
}

/// Direct merge HTTP 408 (timeout) and 429 (including local rate-limit shedding) remain transient
/// retries without setting `merge_refused`, recording an admission refusal, or holding the head.
#[tokio::test]
async fn direct_merge_408_and_429_stay_transient_and_retry_without_merge_refused() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        let mut results = Vec::new();
        for status in [StatusCode::REQUEST_TIMEOUT, StatusCode::TOO_MANY_REQUESTS] {
            github.lock().unwrap().merge_status = status;
            let op = tick_operation(&app, task).await;
            assert_eq!(op.error_code.as_deref(), Some("tasks.pr_merge.github"));
            results.push(op.result);
            assert_eq!(admission_refusal(&s, task).await, Value::Null);
            let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            assert_eq!(shown["data"]["needs_attention"], false, "{shown}");
            assert_eq!(shown["data"]["attention"], Value::Null, "{shown}");
        }
        assert_eq!(
            results,
            [
                Some(json!({"mutation":"direct_merge","reason":"timeout","status":408})),
                Some(json!({"mutation":"direct_merge","reason":"rate_limited","status":429})),
            ]
        );
        // Wait for the 1s `retry-after` backoff recorded by `orbit_github_api` on HTTP 429.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        github.lock().unwrap().merge_status = StatusCode::OK;
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(
            merges(&github),
            [
                (61, HEAD.to_owned()),
                (61, HEAD.to_owned()),
                (61, HEAD.to_owned()),
            ]
        );
    })
    .await;
}

/// Reopening a pull request on the same head releases its permanent merge-refusal hold, clears
/// `merge_refused` attention, and clears the stored permanent `last_admission_refusal` so a
/// subsequent transient error does not keep surfacing the old permanent refusal in `problem`.
#[tokio::test]
async fn reopening_same_head_clears_permanent_refusal_even_if_next_attempt_fails_transiently() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        {
            let mut gh = github.lock().unwrap();
            gh.no_merge_queue = false;
            gh.enqueue_error = Some(json!({
                "type": "UNPROCESSABLE",
                "message": "Pull request refusing to allow a GitHub App to create or update workflow .github/workflows/ci.yml without workflows permission"
            }));
        }
        let op = tick_operation(&app, task).await;
        assert_eq!(
            op.error_code.as_deref(),
            Some("tasks.pr_merge.enqueue_refused")
        );
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.enqueue_refused"
        );
        let (_, before) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(before["data"]["needs_attention"], true, "{before}");
        assert_eq!(
            before["data"]["problem"]["cause"], "GitHub refused the merge",
            "{before}"
        );

        // Switch to a transient enqueue error, then reopen the PR on the same head.
        github.lock().unwrap().enqueue_error = Some(json!({
            "type": "UNPROCESSABLE",
            "message": "Checks pending."
        }));
        let reopen = json!({
            "action": "reopened",
            "pull_request": {"number": 61, "head": {"sha": HEAD}}
        });
        accepted(&s, "pull_request", &reopen, "scheduled").await;
        let latest = operations("tasks.pr_merge").await[0].id;
        let retry = settled(&app, latest, task).await;
        assert_eq!(retry.error_code.as_deref(), Some("tasks.pr_merge.github"));
        assert_eq!(enqueues(&github), [61, 61]);

        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        let (_, after) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(after["data"]["needs_attention"], false, "{after}");
        assert_eq!(after["data"]["attention"], Value::Null, "{after}");
        assert_eq!(after["data"]["problem"], Value::Null, "{after}");
    })
    .await;
}

/// Every way a pull request of Orbit's own repository reaches admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Manual,
    Published,
    Event,
    Sweep,
    Dependency,
    Trusted,
    App,
}

/// A change that must keep a pull request out: of GitHub, or of the Hub's records with the statement that ends it.
#[derive(Clone, Copy)]
enum Change {
    GitHub(fn(&mut GitHub)),
    Hub(&'static str, &'static str),
}

const AUTO_MERGE_OFF: Change = Change::Hub(
    "UPDATE task_project_settings SET auto_merge = 'off'",
    "UPDATE task_project_settings SET auto_merge = 'on'",
);
const NO_DEFAULT: Change = Change::Hub(
    "UPDATE projects SET default_branch = NULL",
    "UPDATE projects SET default_branch = 'main'",
);
const OTHER_DEFAULT: Change = Change::Hub(
    "UPDATE projects SET default_branch = 'release'",
    "UPDATE projects SET default_branch = 'main'",
);
const OTHER_REPOSITORY: Change = Change::Hub(
    "UPDATE projects SET repository_identity = 'github.com/acme/probe-project'",
    "UPDATE projects SET repository_identity = 'github.com/hardimpactdev/orbit'",
);
/// Only a reviewer's approval counts.
const NO_APPROVAL: Change = Change::Hub(
    "UPDATE task_agents SET role = 'implementer'",
    "UPDATE task_agents SET role = 'reviewer'",
);
const HELD: Change = Change::Hub(
    "INSERT INTO task_pull_state (project_id, pull_request, dequeued_sha, dequeued_reason)
     SELECT p.id, n.number, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'MANUAL'
     FROM projects p, (SELECT 61 AS number UNION SELECT 70) n WHERE true
     ON CONFLICT (project_id, pull_request) DO UPDATE SET
        dequeued_sha = excluded.dequeued_sha, dequeued_reason = excluded.dequeued_reason",
    "UPDATE task_pull_state SET dequeued_sha = NULL, dequeued_reason = NULL",
);

fn retarget(github: &mut GitHub) {
    for pull in github.pulls.values_mut() {
        pull["base"]["ref"] = json!("release");
    }
}

fn redraft(github: &mut GitHub) {
    for pull in github.pulls.values_mut() {
        pull["draft"] = json!(true);
    }
}

fn push(github: &mut GitHub) {
    github.moved_green = true;
    for pull in github.pulls.values_mut() {
        pull["head"]["sha"] = json!(MOVED);
    }
}

fn reopen_as_alice(github: &mut GitHub) {
    for pull in github.pulls.values_mut() {
        pull["user"] = json!({"id": 19, "login": "alice", "type": "User"});
    }
}

fn no_queue(github: &mut GitHub) {
    github.no_merge_queue = true;
}

fn other_queue(github: &mut GitHub) {
    github.target_patch = vec![("/node/mergeQueue/id", json!("MQ_2"))];
}

async fn sql(statement: &'static str) {
    db::sql(statement).unwrap().statement().await.unwrap();
}

struct Orbit<'a> {
    app: &'a Application,
    github: &'a MockGitHub,
    s: TestState,
    entry: Entry,
    task: Option<i64>,
    number: u64,
    /// The pull requests as an eligible admission finds them.
    pulls: HashMap<u64, Value>,
}

impl<'a> Orbit<'a> {
    /// An eligible pull request of `hardimpactdev/orbit`, green on its approved head and not queued yet.
    async fn new(app: &'a Application, github: &'a MockGitHub, entry: Entry) -> Self {
        let s = state(app).await;
        let (task, number) = match entry {
            Entry::Trusted => {
                standalone_without_a_queue(&s, github, owner()).await;
                (None, 70)
            }
            Entry::App => {
                standalone_without_a_queue(&s, github, app_bot()).await;
                (None, 70)
            }
            Entry::Dependency => {
                let tasks = group(&s, github, Some(super::webhook::SECRET))
                    .await
                    .map(|(task, _)| task);
                register(app, &tasks).await.unwrap();
                (Some(tasks[0]), 61)
            }
            _ => (Some(published(&s, github).await), 61),
        };
        orbit_repository(github).await;
        let pulls = {
            let mut github = github.lock().unwrap();
            for pull in github.pulls.values_mut() {
                pull["mergeable"] = json!(true);
            }
            github.pulls.clone()
        };
        let orbit = Self {
            app,
            github,
            s,
            entry,
            task,
            number,
            pulls,
        };
        orbit.restore();
        orbit
    }

    /// Ends every change of GitHub.
    fn restore(&self) {
        let mut github = self.github.lock().unwrap();
        github.pulls.clone_from(&self.pulls);
        github.no_merge_queue = false;
        github.moved_green = false;
        github.target_patch.clear();
        github.rules = None;
        github.actions = vec![PASS];
        github.reviews.insert(
            70,
            json!([{"user": owner(), "state": "APPROVED", "commit_id": HEAD}]),
        );
    }

    /// One admission through this entry, until its Operation ended.
    async fn admit(&self) {
        let queue = self.app.resolve::<dyn TaskMergeQueue>().await;
        match self.entry {
            Entry::Manual => {
                run(self.app, &*queue, self.task.unwrap(), self.number).await;
            }
            Entry::Published | Entry::Dependency => {
                queue.task_published(self.task.unwrap()).await.unwrap();
            }
            Entry::Event => {
                let payload = json!({
                    "action": "synchronize", "repository": {"full_name": "hardimpactdev/orbit"},
                    "pull_request": {"number": self.number, "head": {"sha": HEAD}}
                });
                super::webhook::deliver_signed(&self.s, "pull_request", &payload).await;
            }
            Entry::Sweep | Entry::Trusted | Entry::App => tick().await,
        }
        self.settle().await;
    }

    /// Waits until every admission that started ended.
    async fn settle(&self) {
        let host = self.app.resolve::<dyn Host>().await;
        for kind in ["tasks.pr_merge", "tasks.dependency_merge"] {
            for op in operations(kind).await {
                host.wait_operation(op.id, Duration::from_secs(5))
                    .await
                    .unwrap();
            }
        }
        if let Some(task) = self.task {
            crate::api::tests::task_settled(self.app, task).await;
        }
    }

    /// Why the last admission refused. A pull request without a task only logs it.
    async fn reason(&self) -> Option<Value> {
        let task = self.task?;
        Some(if self.entry == Entry::Manual {
            json!(operations("tasks.pr_merge").await[0].error_code)
        } else {
            admission_refusal(&self.s, task).await
        })
    }

    /// What `task:show` tells a person about the pull request. A manual attempt records nothing on the task, so a sweep
    /// meets the same refusal first.
    async fn explanation(&self) -> String {
        let task = self.task.unwrap();
        if self.entry == Entry::Manual {
            tick().await;
        }
        let (_, shown) = call(&self.s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        shown["data"]["problem"]["explanation"]
            .as_str()
            .unwrap_or_else(|| panic!("no problem: {shown}"))
            .to_owned()
    }

    async fn apply(&self, change: Change) {
        match change {
            Change::GitHub(change) => change(&mut self.github.lock().unwrap()),
            Change::Hub(statement, _) => sql(statement).await,
        }
    }

    async fn undo(&self, change: Change) {
        self.restore();
        if let Change::Hub(_, statement) = change {
            sql(statement).await;
        }
    }

    /// Admits the pull request while `change` happens at queue read `read`: 1 is the check before the Operation, 2 the
    /// last GitHub read before the queue request.
    async fn interrupted(&self, read: usize, moment: Moment, change: Change) {
        let started = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        {
            let mut github = self.github.lock().unwrap();
            github.target_reads = 0;
            github.pause_target = Some((read, moment, Arc::clone(&started), Arc::clone(&resume)));
        }
        let changed = async {
            started.notified().await;
            self.apply(change).await;
            resume.notify_one();
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(self.admit(), changed)
        })
        .await
        .expect("the admission reached the paused read");
    }
}

/// No entry merges Orbit directly or queues it anywhere but in the queue of `main`, whether something is wrong before
/// admission starts or changes while it runs. Only the eligible pull request is queued, once.
#[tokio::test]
async fn orbit_queue_only_across_paths() {
    const QUEUE: &str = "tasks.pr_merge.orbit_queue";
    const PROJECT: &str = "tasks.pr_merge.orbit_project";
    const OUTSIDE: &str = "tasks.pr_merge.outside_task";
    const BASE: &str = "tasks.pr_merge.orbit_base";
    const DEFAULT: &str = "tasks.pr_merge.orbit_default";
    let standing: [(&str, Change, &str); 14] = [
        ("no queue", Change::GitHub(no_queue), QUEUE),
        ("another queue", Change::GitHub(other_queue), QUEUE),
        (
            "a pull request without a queue",
            Change::GitHub(|gh| gh.target_patch = vec![("/node/mergeQueue", Value::Null)]),
            QUEUE,
        ),
        (
            "main without a queue",
            Change::GitHub(|gh| gh.target_patch = vec![("/repository/mergeQueue", Value::Null)]),
            QUEUE,
        ),
        (
            "no default branch on GitHub",
            Change::GitHub(|gh| {
                gh.target_patch = vec![("/repository/defaultBranchRef", Value::Null)];
            }),
            DEFAULT,
        ),
        (
            "another default branch on GitHub",
            Change::GitHub(|gh| {
                gh.target_patch = vec![("/repository/defaultBranchRef/name", json!("trunk"))];
            }),
            DEFAULT,
        ),
        (
            "a renamed repository",
            Change::GitHub(|gh| {
                gh.target_patch = vec![("/repository/nameWithOwner", json!("acme/orbit"))];
            }),
            DEFAULT,
        ),
        ("a retarget", Change::GitHub(retarget), BASE),
        (
            "a draft",
            Change::GitHub(redraft),
            "tasks.pr_merge.not_ready",
        ),
        ("no default branch in the Project", NO_DEFAULT, PROJECT),
        (
            "another default branch in the Project",
            OTHER_DEFAULT,
            PROJECT,
        ),
        (
            "auto_merge off",
            AUTO_MERGE_OFF,
            "tasks.pr_merge.auto_merge_off",
        ),
        ("a hold", HELD, "tasks.pr_merge.manually_dequeued"),
        (
            "another repository in the Project",
            OTHER_REPOSITORY,
            OUTSIDE,
        ),
    ];
    // Changes after every check of the first pass, which the live reads or the Hub's own records must catch.
    let early: [(&str, Change); 15] = [
        ("retarget", Change::GitHub(retarget)),
        ("push", Change::GitHub(push)),
        ("draft", Change::GitHub(redraft)),
        ("another author", Change::GitHub(reopen_as_alice)),
        ("queue gone", Change::GitHub(no_queue)),
        ("another queue", Change::GitHub(other_queue)),
        ("checks gone", Change::GitHub(|gh| gh.actions.clear())),
        (
            "rules hidden",
            Change::GitHub(|gh| gh.rules = Some((StatusCode::FORBIDDEN, String::new()))),
        ),
        (
            "rules empty",
            Change::GitHub(|gh| gh.rules = Some((StatusCode::OK, "[]".into()))),
        ),
        (
            "rules failing",
            Change::GitHub(|gh| gh.rules = Some((StatusCode::BAD_GATEWAY, String::new()))),
        ),
        ("auto_merge off", AUTO_MERGE_OFF),
        ("hold", HELD),
        ("no default branch", NO_DEFAULT),
        ("another repository", OTHER_REPOSITORY),
        ("another default branch", OTHER_DEFAULT),
    ];
    // Changes that only the last GitHub read, or the Hub's records after it, can still show.
    let late: [(&str, Change); 9] = [
        ("retarget", Change::GitHub(retarget)),
        ("push", Change::GitHub(push)),
        ("draft", Change::GitHub(redraft)),
        ("queue gone", Change::GitHub(no_queue)),
        ("another queue", Change::GitHub(other_queue)),
        ("auto_merge off", AUTO_MERGE_OFF),
        ("hold", HELD),
        ("another default branch", OTHER_DEFAULT),
        ("another repository", OTHER_REPOSITORY),
    ];
    for entry in [
        Entry::Manual,
        Entry::Published,
        Entry::Event,
        Entry::Sweep,
        Entry::Dependency,
        Entry::Trusted,
        Entry::App,
    ] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, entry).await;
            for (name, change, code) in standing {
                // Reactive entries complete ready `auto_merge: off` PRs immediately instead of parking with
                // `tasks.pr_merge.auto_merge_off`.
                if name == "auto_merge off"
                    && matches!(
                        entry,
                        Entry::Published | Entry::Event | Entry::Sweep | Entry::Dependency
                    )
                {
                    continue;
                }
                // A delivery for a repository no Project uses reaches nothing that could record a reason.
                let unknown = entry == Entry::Event && name == "another repository in the Project";
                orbit.apply(change).await;
                orbit.admit().await;
                no_writes(&github);
                if let Some(reason) = orbit.reason().await.filter(|_| !unknown) {
                    assert_eq!(reason, code, "{entry:?}: {name}");
                    // What a person reads names the cause and who repairs it, and never a way around the queue.
                    let words: &[&str] = match code {
                        BASE => &[
                            "merge queue of main",
                            "author must change its target to main",
                        ],
                        DEFAULT => &["main as the default branch", "repository administrator"],
                        QUEUE => &["merge queue of main", "repository administrator"],
                        PROJECT => &["default branch main", "manages the Hub"],
                        _ => &[],
                    };
                    if !words.is_empty() {
                        let shown = orbit.explanation().await;
                        assert!(!shown.contains("by hand"), "{entry:?}: {name}: {shown}");
                        for word in words {
                            assert!(shown.contains(word), "{entry:?}: {name}: {shown}");
                        }
                        assert_eq!(code == QUEUE, shown.contains("shows none"), "{shown}");
                    }
                }
                orbit.undo(change).await;
            }
            let mut races: Vec<_> = early
                .into_iter()
                .map(|(name, change)| (name, 1, Moment::AnsweredBefore, change))
                .chain(
                    late.into_iter()
                        .map(|(name, change)| (name, 2, Moment::AnsweredAfter, change)),
                )
                .collect();
            if entry == Entry::App {
                races.push((
                    "approval gone",
                    1,
                    Moment::AnsweredBefore,
                    Change::GitHub(|gh| gh.reviews.clear()),
                ));
            } else if entry != Entry::Trusted {
                races.push(("approval gone", 1, Moment::AnsweredBefore, NO_APPROVAL));
                races.push(("approval gone", 2, Moment::AnsweredAfter, NO_APPROVAL));
            }
            for (name, read, moment, change) in races {
                orbit.interrupted(read, moment, change).await;
                let writes = (enqueues(&github), merges(&github));
                assert_eq!(
                    writes,
                    (Vec::new(), Vec::new()),
                    "{entry:?}: {name} at read {read}"
                );
                orbit.undo(change).await;
            }

            // Nothing but those changes kept it out, and a queued pull request is left alone.
            for _ in 0..2 {
                orbit.admit().await;
                assert_eq!(enqueues(&github), [orbit.number], "{entry:?}");
            }
            assert!(merges(&github).is_empty());
            if entry != Entry::Manual && orbit.task.is_some() {
                assert_eq!(orbit.reason().await, Some(Value::Null));
            }
        })
        .await;
    }
}

/// GitHub refuses the request because the queue just went: Orbit says so and never merges instead.
#[tokio::test]
async fn orbit_losing_its_queue_during_the_request_never_merges() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let orbit = Orbit::new(&app, &github, Entry::Sweep).await;
        github.lock().unwrap().enqueue_error =
            Some(json!({"message": "Merge queue is not enabled for this branch"}));
        orbit
            .interrupted(3, Moment::AnsweredAfter, Change::GitHub(no_queue))
            .await;
        assert_eq!(orbit.reason().await.unwrap(), "tasks.pr_merge.orbit_queue");
        orbit.admit().await;
        assert_eq!(enqueues(&github), [61]);
        assert!(merges(&github).is_empty());
    })
    .await;
}

/// Green checks never stand in for rules GitHub does not show, or that do not require the queue and the aggregate.
#[tokio::test]
async fn orbit_policy_unreadable_blocks() {
    const POLICY: &str = "tasks.pr_merge.orbit_policy";
    const GITHUB: &str = "tasks.pr_merge.github";
    let queue = json!({"type": "merge_queue", "parameters": {}});
    let checks = |checks: Value| json!({"type": "required_status_checks", "parameters": {"required_status_checks": checks}});
    let aggregate = |app: Value| json!([{"context": REQUIRED, "integration_id": app}]);
    let secret = format!("Bearer {TOKEN}");
    let rules = [
        (StatusCode::FORBIDDEN, json!({"message": secret}), POLICY),
        (StatusCode::NOT_FOUND, json!({"message": secret}), POLICY),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"message": secret}),
            UNREAD,
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"message": secret}),
            UNREAD,
        ),
        // No list, and a rule cut off before its checks.
        (StatusCode::OK, json!({"message": secret}), UNREAD),
        (
            StatusCode::OK,
            json!([queue, {"type": "required_status_checks"}]),
            UNREAD,
        ),
        (StatusCode::OK, json!([]), POLICY),
        (StatusCode::OK, json!([queue]), POLICY),
        (
            StatusCode::OK,
            json!([checks(aggregate(json!(15368)))]),
            POLICY,
        ),
        (StatusCode::OK, json!([queue, checks(json!([]))]), POLICY),
        // The aggregate of any App, of another one, and another check in its place.
        (
            StatusCode::OK,
            json!([queue, checks(json!([{"context": REQUIRED}]))]),
            POLICY,
        ),
        (
            StatusCode::OK,
            json!([queue, checks(aggregate(json!(-1)))]),
            POLICY,
        ),
        (
            StatusCode::OK,
            json!([queue, checks(aggregate(json!(42)))]),
            POLICY,
        ),
        (
            StatusCode::OK,
            json!([
                queue,
                checks(json!([{"context": "lint", "integration_id": 15368}]))
            ]),
            POLICY,
        ),
    ];
    for entry in [Entry::Sweep, Entry::Trusted, Entry::App] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, entry).await;
            let lint: ActionsRun = ("lint", "completed", Some("success"));
            for (status, body, code) in &rules {
                {
                    let mut gh = github.lock().unwrap();
                    gh.actions = vec![PASS, lint];
                    gh.rules = Some((*status, body.to_string()));
                }
                match orbit.task {
                    Some(task) => denied(&app, &github, task, code).await,
                    None => {
                        orbit.admit().await;
                        no_writes(&github);
                    }
                }
            }
            if let Some(task) = orbit.task {
                let op = operations("tasks.pr_merge").await.remove(0);
                let shown = db::get_operation(op.id).await.unwrap().unwrap().error.unwrap();
                assert!(shown.contains("`Required checks`") && shown.contains("administrator"), "{shown}");
                let (_, shown) =
                    call(&orbit.s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
                assert_eq!(shown["data"]["problem"]["cause"], "Rules of main are incomplete", "{shown}");
            }

            // What branch protection requires counts beside the rules. An optional failure does not.
            let optional: ActionsRun = ("traffic", "completed", Some("failure"));
            {
                let mut gh = github.lock().unwrap();
                gh.rules = None;
                gh.required_checks = vec![json!({"context": "lint", "app_id": 15368})];
                gh.actions = vec![PASS, optional];
            }
            for red in [None, Some(("lint", "in_progress", None)), Some(("lint", "completed", Some("failure")))] {
                github.lock().unwrap().actions = [PASS, optional].into_iter().chain(red).collect();
                match orbit.task {
                    Some(task) if red.is_none_or(|run| run.1 != "completed") => {
                        denied(&app, &github, task, CI).await;
                    }
                    // Red CI starts the task's own repair, which is not this test's.
                    Some(_) => {}
                    None => {
                        orbit.admit().await;
                        no_writes(&github);
                    }
                }
            }
            github.lock().unwrap().actions = vec![PASS, optional, lint];
            orbit.admit().await;
            assert_eq!(enqueues(&github), [orbit.number]);
            assert!(merges(&github).is_empty());

            // GitHub's own words about a failed queue read are kept without the credential in them.
            if let Some(task) = orbit.task {
                github.lock().unwrap().queue_reply = Some(json!({
                    "data": {"repository": null, "node": null},
                    "errors": [{"type": "FORBIDDEN", "message": format!("Queue hidden. Authorization: {secret}")}]
                }));
                let queue = app.resolve::<dyn TaskMergeQueue>().await;
                let op = run(&app, &*queue, task, 61).await;
                assert_eq!(op.error_code.as_deref(), Some(GITHUB));
                assert_eq!(op.result.unwrap()["graphql_message"], "Queue hidden. Authorization: [REDACTED]");
                assert_operations_hold_none_of(&[TOKEN]).await;
            }
        })
        .await;
    }
}

/// Makes GitHub fail a read, with a body that must never be shown.
type Failure = fn(&mut GitHub, String);

/// One failed read of what `main` requires is shown with who helps, on the task, on the manual Operation and in the log for
/// a pull request without a task. It holds nothing, and the next pass clears it.
#[tokio::test]
async fn orbit_shows_an_unread_policy_until_it_recovers() {
    let secret = json!({"message": format!("Bearer {TOKEN}")}).to_string();
    let failures: [(&str, Failure); 4] = [
        ("rules answer 503", |gh, body| {
            gh.rules = Some((StatusCode::SERVICE_UNAVAILABLE, body));
        }),
        ("a rule without its checks", |gh, _| {
            let rules = json!([{"type": "merge_queue"}, {"type": "required_status_checks"}]);
            gh.rules = Some((StatusCode::OK, rules.to_string()));
        }),
        ("protection answers 503", |gh, body| {
            gh.protection = Some((StatusCode::SERVICE_UNAVAILABLE, body));
        }),
        ("protection is malformed", |gh, body| {
            gh.protection = Some((StatusCode::OK, body));
        }),
    ];
    let named = |text: &str| {
        text.contains("what main requires")
            && text.contains("again by itself")
            && text.contains("repository administrator")
            && !text.contains(TOKEN)
    };
    for (name, fail) in failures {
        for entry in [Entry::Sweep, Entry::Dependency, Entry::Trusted, Entry::App] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let orbit = Orbit::new(&app, &github, entry).await;
                fail(&mut github.lock().unwrap(), secret.clone());
                let logs = logged(tick()).await;
                no_writes(&github);
                assert!(!logs.contains(TOKEN), "{name}: {logs}");
                if let Some(task) = orbit.task {
                    assert_eq!(
                        admission_refusal(&orbit.s, task).await,
                        UNREAD,
                        "{entry:?}: {name}"
                    );
                    let shown = orbit.explanation().await;
                    assert!(named(&shown), "{entry:?}: {name}: {shown}");
                    assert!(operations("tasks.pr_merge").await.is_empty());
                    assert!(operations("tasks.dependency_merge").await.is_empty());
                } else {
                    let line = logs.lines().find(|line| {
                        line.contains("Could not decide the pull request's admission")
                    });
                    assert!(line.is_some_and(named), "{entry:?}: {name}: {logs}");
                }
                if entry == Entry::Sweep {
                    let queue = app.resolve::<dyn TaskMergeQueue>().await;
                    let op = run(&app, &*queue, orbit.task.unwrap(), 61).await;
                    assert_eq!(op.error_code.as_deref(), Some(UNREAD), "{name}");
                    assert!(
                        named(op.error.as_deref().unwrap()),
                        "{name}: {:?}",
                        op.error
                    );
                    assert_eq!(
                        admission_refusal(&orbit.s, orbit.task.unwrap()).await,
                        UNREAD
                    );
                    assert_operations_hold_none_of(&[TOKEN]).await;
                }

                github.lock().unwrap().protection = None;
                orbit.restore();
                orbit.admit().await;
                assert_eq!(enqueues(&github), [orbit.number], "{entry:?}: {name}");
                assert!(merges(&github).is_empty());
                let Some(task) = orbit.task else { return };
                assert_eq!(admission_refusal(&orbit.s, task).await, Value::Null);
                assert_eq!(
                    cause(&orbit.s, task).await,
                    Value::Null,
                    "{entry:?}: {name}"
                );

                // A queued pull request waits for nothing.
                fail(&mut github.lock().unwrap(), secret.clone());
                tick().await;
                assert_eq!(
                    admission_refusal(&orbit.s, task).await,
                    Value::Null,
                    "{entry:?}: {name}"
                );
                assert_eq!(
                    cause(&orbit.s, task).await,
                    Value::Null,
                    "{entry:?}: {name}"
                );
            })
            .await;
        }
    }
}

/// A failed policy read says only what nothing else says already, also when it fails right before the queue request.
#[tokio::test]
async fn orbit_unread_policy_keeps_every_other_reason() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let orbit = Orbit::new(&app, &github, Entry::Sweep).await;
        let task = orbit.task.unwrap();
        let unavailable = Change::GitHub(|gh| {
            gh.rules = Some((StatusCode::SERVICE_UNAVAILABLE, String::new()));
        });
        for (change, code) in [
            (NO_APPROVAL, "tasks.pr_merge.review_required"),
            (HELD, "tasks.pr_merge.manually_dequeued"),
            (NO_DEFAULT, "tasks.pr_merge.orbit_project"),
        ] {
            orbit.apply(change).await;
            orbit.apply(unavailable).await;
            tick().await;
            assert_eq!(admission_refusal(&orbit.s, task).await, code);
            assert_ne!(cause(&orbit.s, task).await, UNREAD_CAUSE, "{code}");
            orbit.undo(change).await;
        }
        orbit.restore();
        orbit
            .interrupted(1, Moment::AnsweredBefore, unavailable)
            .await;
        assert_eq!(orbit.reason().await.unwrap(), UNREAD);
        no_writes(&github);

        // A failed read of the checks themselves stays what it was, and records nothing.
        orbit.restore();
        sql("UPDATE tasks SET admission_refusal = NULL, admission_refused_head = NULL").await;
        github.lock().unwrap().check_page = Some(json!({"total_count": 1, "check_runs": []}));
        denied(&app, &github, task, "tasks.pr_merge.github").await;
        assert_eq!(admission_refusal(&orbit.s, task).await, Value::Null);
    })
    .await;
}

/// Another repository keeps its behavior: a failed read of its rules is any failed read, and hidden rules are none.
#[tokio::test]
async fn other_repositories_keep_their_answers_to_unread_and_hidden_rules() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().rules = Some((StatusCode::SERVICE_UNAVAILABLE, String::new()));
        denied(&app, &github, task, "tasks.pr_merge.github").await;
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        github.lock().unwrap().rules = Some((StatusCode::FORBIDDEN, String::new()));
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
    })
    .await;
}

/// Everything `work` logs.
async fn logged(work: impl Future<Output = ()>) -> String {
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    // With a single subscriber alive, a line first written by another test's thread counts as one nobody wants, for good.
    // A second one that stays makes `tracing` ask them all.
    static ANOTHER: std::sync::LazyLock<tracing::Dispatch> = std::sync::LazyLock::new(|| {
        tracing_subscriber::registry()
            .with(tracing_subscriber::filter::LevelFilter::INFO)
            .into()
    });
    std::sync::LazyLock::force(&ANOTHER);

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    work.with_subscriber(subscriber).await;
    let logs = sink.0.lock().unwrap().clone();
    String::from_utf8(logs).unwrap()
}

#[tokio::test]
async fn a_line_another_thread_writes_first_is_still_logged() {
    fn write() {
        tracing::warn!("written elsewhere first");
    }
    let logs = logged(async {
        std::thread::spawn(write).join().unwrap();
        write();
    })
    .await;
    assert_eq!(logs.matches("written elsewhere first").count(), 1, "{logs}");
}

/// The cause of the problem `task:show` gives the task, or null.
async fn cause(s: &TestState, task: i64) -> Value {
    let (_, shown) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    shown["data"]["problem"]["cause"].clone()
}

fn rules_unavailable(github: &mut GitHub) {
    github.rules = Some((StatusCode::SERVICE_UNAVAILABLE, String::new()));
}

/// Whichever read of the pass fails, and whatever the task recorded before, a person sees that the rules of `main` could
/// not be read. The first complete read ends that, and the pull request goes on.
#[tokio::test]
async fn orbit_shows_an_unread_policy_from_every_read_and_beside_every_wait() {
    /// What the task is in when the read fails, by the statement that puts it there.
    const EARLIER: [(&str, Option<&str>, Option<&str>); 6] = [
        // The reads before admission: the refresh of a pending rerun comes first.
        (
            "a pending rerun",
            Some("INSERT INTO task_ci_retries (project_id, pull_request, head_sha, task_id, run_id, attempt, state,
                      signatures, evidence, claimed_at, updated_at)
                  SELECT project_id, 61, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', id, 5, 1, 'pending', '[]',
                      'evidence', strftime('%Y-%m-%dT%H:%M:%fZ'), strftime('%Y-%m-%dT%H:%M:%fZ') FROM tasks"),
            Some("tasks.pr_merge.ci_retry"),
        ),
        ("a base branch repair", None, Some("tasks.pr_merge.main_red")),
        ("an outage", None, Some("tasks.pr_merge.ci_infra_failure")),
        ("a repeated failure", None, Some("tasks.pr_merge.ci_repeated_failure")),
        // Left from an earlier pass: neither says why the pull request waits now.
        ("an old refusal", None, Some("tasks.pr_merge.ci_not_green")),
        (
            "an admission whose dequeue was never delivered",
            Some("UPDATE task_publications SET pr_enqueued_at = '2026-12-20T10:00:00.000000Z'"),
            None,
        ),
    ];
    for (name, statement, waits) in EARLIER {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, Entry::Sweep).await;
            let task = orbit.task.unwrap();
            if let Some(statement) = statement {
                sql(statement).await;
            }
            if let Some(code) = waits {
                db::sql("UPDATE tasks SET admission_refusal = ?1, admission_refused_head = ?2, admission_refused_at = ?3")
                    .unwrap()
                    .bind(code)
                    .bind(HEAD)
                    .bind(db::ts(Utc::now()))
                    .statement()
                    .await
                    .unwrap();
            }
            rules_unavailable(&mut github.lock().unwrap());
            for _ in 0..2 {
                tick().await;
                assert_eq!(cause(&orbit.s, task).await, UNREAD_CAUSE, "{name}");
                // What a repair or a rerun reads back is still there.
                let kept = waits.filter(|code| *code != CI).unwrap_or(UNREAD);
                assert_eq!(admission_refusal(&orbit.s, task).await, kept, "{name}");
                no_writes(&github);
            }
            orbit.restore();
            orbit.admit().await;
            assert_eq!(cause(&orbit.s, task).await, Value::Null, "{name}");
            assert_eq!(admission_refusal(&orbit.s, task).await, Value::Null, "{name}");
            assert_eq!(enqueues(&github), [61], "{name}");
            assert!(merges(&github).is_empty());
        })
        .await;
    }
}

/// Orbit's own repository waits for `Required checks` however little GitHub shows, and never looks for workflow files.
#[tokio::test]
async fn orbit_never_admits_a_head_without_ci() {
    for entry in [
        Entry::Manual,
        Entry::Sweep,
        Entry::Dependency,
        Entry::Trusted,
    ] {
        for (rules, code) in [
            (None, CI),
            (
                Some((StatusCode::OK, "[]".to_owned())),
                "tasks.pr_merge.orbit_policy",
            ),
        ] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let orbit = Orbit::new(&app, &github, entry).await;
                {
                    let mut github = github.lock().unwrap();
                    github.silent = true;
                    github.rules = rules;
                }
                requests(&github);
                orbit.admit().await;
                no_writes(&github);
                let reads = requests(&github);
                assert!(reads.iter().any(|line| line.ends_with("/check-runs")));
                assert!(!reads.iter().any(|line| line.contains("/git/trees/")));
                if orbit.task.is_some() {
                    assert_eq!(orbit.reason().await, Some(json!(code)));
                }
            })
            .await;
        }
    }
}

/// An approved draft only waits for its CI before Orbit marks it ready, so an unread policy is what a person sees there
/// too. A draft still in review waits for that, and one a person made waits for them.
#[tokio::test]
async fn orbit_shows_an_unread_policy_on_its_approved_draft() {
    for auto_merge in [true, false] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, Entry::Sweep).await;
            let task = orbit.task.unwrap();
            if !auto_merge {
                orbit.apply(AUTO_MERGE_OFF).await;
            }
            redraft(&mut github.lock().unwrap());
            rules_unavailable(&mut github.lock().unwrap());
            tick().await;
            assert_ne!(cause(&orbit.s, task).await, UNREAD_CAUSE);

            sql("INSERT INTO task_workflows (task_id, state) SELECT id, '{}' FROM tasks WHERE true
                 ON CONFLICT (task_id) DO NOTHING")
            .await;
            db::sql("UPDATE task_workflows SET state = json(?1)")
                .unwrap()
                .bind(
                    json!({"work": task, "step": {"Approved": HEAD},
                        "orchestration": {"implementer_agent": "per_subtask", "reviewer_agent": "per_task_group"}})
                    .to_string(),
                )
                .statement()
                .await
                .unwrap();
            managed_draft(task, HEAD, DraftReview::Received).await;
            orbit.apply(NO_APPROVAL).await;
            tick().await;
            assert_ne!(cause(&orbit.s, task).await, UNREAD_CAUSE);
            sql("UPDATE task_agents SET role = 'reviewer'").await;

            tick().await;
            assert_eq!(cause(&orbit.s, task).await, UNREAD_CAUSE);
            no_writes(&github);

            github.lock().unwrap().rules = None;
            orbit.admit().await;
            crate::extensions::settle_background().await;
            assert_eq!(cause(&orbit.s, task).await, Value::Null);
            let gh = github.lock().unwrap();
            assert_eq!(gh.ready_calls, 1);
            assert_eq!(gh.enqueues.len(), usize::from(auto_merge));
            assert!(gh.merges.is_empty());
        })
        .await;
    }
}

/// A manual attempt shows its reason on the task too, and the next one that reads the rules ends it. A pull request
/// someone queued on GitHub waits for nothing, though Orbit recorded no admission.
#[tokio::test]
async fn orbit_manual_admission_shows_and_ends_an_unread_policy() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let orbit = Orbit::new(&app, &github, Entry::Manual).await;
        let task = orbit.task.unwrap();
        rules_unavailable(&mut github.lock().unwrap());
        {
            let mut github = github.lock().unwrap();
            github.queued.push(61);
            github.queue_event(61, json!({"__typename": "AddedToMergeQueueEvent"}));
        }
        orbit.admit().await;
        assert_eq!(orbit.reason().await.unwrap(), UNREAD);
        tick().await;
        assert_eq!(cause(&orbit.s, task).await, Value::Null);

        github
            .lock()
            .unwrap()
            .evict(61, Some("QUEUE_CLEARED"), None);
        orbit.admit().await;
        assert_eq!(cause(&orbit.s, task).await, UNREAD_CAUSE);
        assert_eq!(admission_refusal(&orbit.s, task).await, UNREAD);
        no_writes(&github);

        orbit.restore();
        orbit.admit().await;
        assert_eq!(cause(&orbit.s, task).await, Value::Null);
        assert_eq!(admission_refusal(&orbit.s, task).await, Value::Null);
        assert_eq!(enqueues(&github), [61]);
        assert!(merges(&github).is_empty());
    })
    .await;
}

/// What GitHub shows once the rules of `main` can be read again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recovery {
    Eligible,
    /// Someone queued the pull request meanwhile.
    Queued,
    /// The same, while the rules still cannot be read.
    QueuedUnread,
    ChecksRun,
}

/// A merged pull request lets the next one of its group in without any event of that one. The read made for it then ends
/// what an earlier failed read showed on it, whatever its admission still waits for.
#[tokio::test]
async fn orbit_a_merged_predecessor_ends_the_unread_policy_of_the_next_task() {
    for recovery in [
        Recovery::Eligible,
        Recovery::Queued,
        Recovery::QueuedUnread,
        Recovery::ChecksRun,
    ] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, Entry::Dependency).await;
            let first = orbit.task.unwrap();
            let next: i64 = db::sql(
                "SELECT task_id FROM task_publications WHERE json_extract(pull_request, '$.number') = 62",
            )
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
            let queue = app.resolve::<dyn TaskMergeQueue>().await;
            close(&github, 61, true);

            rules_unavailable(&mut github.lock().unwrap());
            assert_eq!(queue.task_published(first).await.unwrap_err().code, UNREAD);
            assert_eq!(cause(&orbit.s, next).await, UNREAD_CAUSE, "{recovery:?}");
            assert_eq!(admission_refusal(&orbit.s, next).await, UNREAD);
            no_writes(&github);

            {
                let mut gh = github.lock().unwrap();
                if recovery != Recovery::QueuedUnread {
                    gh.rules = None;
                }
                match recovery {
                    Recovery::Eligible => {}
                    Recovery::Queued | Recovery::QueuedUnread => gh.queued.push(62),
                    Recovery::ChecksRun => gh.actions = vec![(REQUIRED, "in_progress", None)],
                }
            }
            // Only deliveries about the first task's pull request, the last one twice.
            for _ in 0..2 {
                let delivered = queue.task_published(first).await;
                assert_eq!(delivered.is_err(), recovery == Recovery::QueuedUnread);
                for op in operations("tasks.dependency_merge").await {
                    assert_eq!(
                        settled(&app, op.id, next).await.status,
                        db::Status::Succeeded
                    );
                }
                assert_eq!(cause(&orbit.s, next).await, Value::Null, "{recovery:?}");
                let waits = if recovery == Recovery::ChecksRun {
                    json!(CI)
                } else {
                    Value::Null
                };
                assert_eq!(admission_refusal(&orbit.s, next).await, waits, "{recovery:?}");
                let expected: &[u64] = if recovery == Recovery::Eligible { &[62] } else { &[] };
                assert_eq!(enqueues(&github), expected, "{recovery:?}");
                assert!(merges(&github).is_empty());
            }
        })
        .await;
    }
}

/// A manual attempt that reads the rules ends the warning though the checks still run, keeps what the task waits for, and
/// a rule read that fails again shows again.
#[tokio::test]
async fn orbit_a_manual_attempt_ends_the_unread_policy_while_checks_run() {
    const RETRY: &str = "tasks.pr_merge.ci_retry";
    for waits in [None, Some(RETRY)] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, Entry::Manual).await;
            let task = orbit.task.unwrap();
            if waits.is_some() {
                sql(
                    "UPDATE tasks SET admission_refusal = 'tasks.pr_merge.ci_retry',
                         admission_refused_head = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                         admission_refused_at = strftime('%Y-%m-%dT%H:%M:%fZ')",
                )
                .await;
            }
            for _ in 0..2 {
                rules_unavailable(&mut github.lock().unwrap());
                orbit.admit().await;
                assert_eq!(orbit.reason().await.unwrap(), UNREAD);
                assert_eq!(cause(&orbit.s, task).await, UNREAD_CAUSE);
                assert_eq!(
                    admission_refusal(&orbit.s, task).await,
                    waits.unwrap_or(UNREAD)
                );

                {
                    let mut gh = github.lock().unwrap();
                    gh.rules = None;
                    gh.actions = vec![(REQUIRED, "in_progress", None)];
                }
                orbit.admit().await;
                assert_eq!(orbit.reason().await.unwrap(), CI);
                assert_eq!(cause(&orbit.s, task).await, Value::Null);
                assert_eq!(admission_refusal(&orbit.s, task).await, json!(waits));
                no_writes(&github);
            }
        })
        .await;
    }
}

/// An unmanaged App-authored draft whose latest GitHub draft transition came from Orbit's own App bot
/// (for example a pre-existing manual task whose draft marker was stripped, even with a stale `redrafted` hold
/// already recorded) self-heals to Ready on periodic reconciliation and enters the merge queue.
/// With `auto_merge: off`, a self-healed bot draft immediately completes and destroys its task instance.
#[tokio::test]
async fn bot_owned_unmanaged_draft_self_heals_on_reconcile_and_admits_or_completes() {
    for (auto_merge, opened_directly) in [(true, false), (false, true)] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            let task = published(&s, &github).await;
            if !auto_merge {
                assert_eq!(
                    patch_project(&s, json!({"auto_merge": "off"})).await.0,
                    StatusCode::OK
                );
            }
            // Simulate a stranded task with no managed draft row, stale `redrafted` hold, and `not_ready` refusal.
            db::sql(
                "UPDATE tasks
                 SET merge_hold = 'redrafted',
                     merge_hold_head = ?2,
                     merge_hold_at = strftime('%Y-%m-%dT%H:%M:%fZ'),
                     admission_refusal = 'tasks.pr_merge.not_ready'
                 WHERE id = ?1",
            )
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .statement()
            .await
            .unwrap();
            {
                let mut gh = github.lock().unwrap();
                gh.no_merge_queue = false;
                let pull = gh.pulls.get_mut(&61).unwrap();
                pull["draft"] = json!(true);
                pull["mergeable"] = json!(true);
                if opened_directly {
                    gh.opened_as_draft.insert(61);
                } else {
                    gh.draft_events.insert(
                        61,
                        vec![json!({
                            "__typename": "ConvertToDraftEvent",
                            "actor": {"__typename": "Bot", "databaseId": 18}
                        })],
                    );
                }
            }

            if auto_merge {
                assert_eq!(
                    tick_operation(&app, task).await.status,
                    db::Status::Succeeded
                );
            } else {
                tick().await;
            }
            crate::extensions::settle_background().await;

            assert_eq!(github.lock().unwrap().ready_calls, 1);
            assert_eq!(github.lock().unwrap().pulls[&61]["draft"], json!(false));
            let hold: Option<String> = db::sql("SELECT merge_hold FROM tasks WHERE id = ?1")
                .unwrap()
                .bind(task)
                .scalar()
                .await
                .unwrap()
                .flatten();
            assert_eq!(hold, None);
            let pr_ready: Option<String> =
                db::sql("SELECT pr_ready_at FROM task_publications WHERE task_id = ?1")
                    .unwrap()
                    .bind(task)
                    .scalar()
                    .await
                    .unwrap()
                    .flatten();
            assert!(pr_ready.is_some());

            if auto_merge {
                assert_eq!(enqueues(&github), [61]);
                assert_eq!(admission_refusal(&s, task).await, Value::Null);
            } else {
                assert!(enqueues(&github).is_empty());
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                loop {
                    let (_, shown) =
                        call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
                    if shown["data"]["status"] == "completed"
                        && shown["data"]["instance_id"].is_null()
                    {
                        assert_eq!(shown["data"]["merged_at"], Value::Null, "{shown}");
                        break;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "auto_merge: off self-healed bot draft never completed: {shown}"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        })
        .await;
    }
}

/// Self-heal never overrides a human or other-bot redraft, and never promotes a bot draft whose head is unapproved,
/// has red CI, is unmergeable/unknown, or has an active dequeue hold.
#[tokio::test]
async fn bot_owned_draft_self_heal_respects_human_redrafts_and_all_gates() {
    #[derive(Clone, Copy, Debug)]
    enum Guard {
        HumanRedraft,
        OtherBotRedraft,
        UnapprovedHead,
        RedCi,
        Conflicted,
        UnknownMergeable,
        ManualDequeueHold,
    }
    for guard in [
        Guard::HumanRedraft,
        Guard::OtherBotRedraft,
        Guard::UnapprovedHead,
        Guard::RedCi,
        Guard::Conflicted,
        Guard::UnknownMergeable,
        Guard::ManualDequeueHold,
    ] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            let task = published(&s, &github).await;
            {
                let mut gh = github.lock().unwrap();
                gh.no_merge_queue = false;
                let pull = gh.pulls.get_mut(&61).unwrap();
                pull["draft"] = json!(true);
                pull["mergeable"] = match guard {
                    Guard::Conflicted => json!(false),
                    Guard::UnknownMergeable => Value::Null,
                    _ => json!(true),
                };
                if matches!(guard, Guard::RedCi) {
                    gh.failing_ci = true;
                }
                let actor = match guard {
                    Guard::HumanRedraft => json!({"__typename": "User"}),
                    Guard::OtherBotRedraft => json!({"__typename": "Bot", "databaseId": 999}),
                    _ => json!({"__typename": "Bot", "databaseId": 18}),
                };
                gh.draft_events.insert(
                    61,
                    vec![json!({"__typename": "ConvertToDraftEvent", "actor": actor})],
                );
            }
            if matches!(guard, Guard::UnapprovedHead) {
                db::sql("DELETE FROM task_handoffs WHERE task_id = ?1")
                    .unwrap()
                    .bind(task)
                    .statement()
                    .await
                    .unwrap();
            }
            if matches!(guard, Guard::ManualDequeueHold) {
                db::sql(
                    "INSERT INTO task_pull_state (project_id, pull_request, dequeued_sha, dequeued_reason)
                     SELECT project_id, 61, ?2, 'MANUAL' FROM tasks WHERE id = ?1",
                )
                .unwrap()
                .bind(task)
                .bind(HEAD)
                .statement()
                .await
                .unwrap();
            }

            tick().await;
            crate::extensions::settle_background().await;

            no_writes(&github);
            assert_eq!(
                github.lock().unwrap().pulls[&61]["draft"],
                json!(true),
                "{guard:?}"
            );
            let hold: Option<String> = db::sql("SELECT merge_hold FROM tasks WHERE id = ?1")
                .unwrap()
                .bind(task)
                .scalar()
                .await
                .unwrap()
                .flatten();
            if matches!(guard, Guard::HumanRedraft | Guard::OtherBotRedraft) {
                assert_eq!(hold.as_deref(), Some("redrafted"), "{guard:?}");
                assert_eq!(
                    admission_refusal(&s, task).await,
                    json!("tasks.pr_merge.not_ready"),
                    "{guard:?}"
                );
            } else {
                assert_ne!(hold.as_deref(), Some("redrafted"), "{guard:?}");
            }
        })
        .await;
    }
}
