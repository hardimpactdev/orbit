//! Task admission with and without a merge queue on the base branch.

use super::base_updates::Remote;
use super::reconcile::{auto_merge_project, owner, standalone, tick};
use super::webhook::{accepted, admission_refusal, operations};
use super::*;

const REFUSED: &str = "tasks.pr_merge.direct_merge_refused";

fn enqueues(github: &MockGitHub) -> Vec<u64> {
    github.lock().unwrap().enqueues.clone()
}

fn merges(github: &MockGitHub) -> Vec<(u64, String)> {
    github.lock().unwrap().merges.clone()
}

async fn published(s: &TestState, github: &MockGitHub) -> i64 {
    let project = auto_merge_project(s).await;
    let (task, _) = task(project, BRANCH, SERVING_NODE).await;
    publication(task, 61, HEAD).await;
    let mut pull = pull_json(61, BRANCH);
    pull["mergeable"] = json!(true);
    let mut github = github.lock().unwrap();
    github.pulls.insert(61, pull);
    github.no_merge_queue = true;
    task
}

async fn tick_operation(app: &Application, task: i64) -> db::Operation {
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

fn no_writes(github: &MockGitHub) {
    let calls = github.lock().unwrap();
    assert!(calls.enqueues.is_empty(), "{:?}", calls.enqueues);
    assert!(calls.merges.is_empty(), "{:?}", calls.merges);
    assert_eq!(calls.ready_calls, 0);
}

/// Exercise both callers on the same live PR. An incomplete read fails the automatic pass
/// without recording a decision, while the explicit Operation reports the GitHub error.
async fn denied(app: &Application, github: &MockGitHub, task: i64, code: &str) {
    let queue = app.resolve::<dyn TaskMergeQueue>().await;
    let before = operations("tasks.pr_merge").await.len();
    let result = queue.task_published(task).await;
    if code == "tasks.pr_merge.github" {
        assert_eq!(result.unwrap_err().code, code);
    } else {
        result.unwrap();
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
            assert_eq!(tick_operation(&app, task).await.status, db::Status::Succeeded);
            // The admission read reused exactly this pass's runs and statuses.
            assert_eq!(github.lock().unwrap().ci_reads, reads + 2);
            if direct {
                assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
                assert!(enqueues(&github).is_empty());
            } else {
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
                gh.ci_reads
            };
            let updated = host
                .ready_task_pull_request(
                    instance,
                    orbit_extension::ReviewedPullRequest {
                        draft: false,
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
                    (&json!("Ready"), &json!("Reviewed"))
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
        tick().await;
        assert_eq!(github.lock().unwrap().pulls[&61]["draft"], false);
        // Keep a human's explicit conversion back to draft.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        tick().await;
        let gh = github.lock().unwrap();
        assert_eq!(gh.ready_calls, 1);
        assert_eq!(gh.pulls[&61]["draft"], true);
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
/// the question. A failure that came back still holds the new head, and says whose it is.
#[tokio::test]
async fn updating_the_branch_answers_a_ci_question_and_keeps_a_shared_hold() {
    let remote = Remote::new();
    let github = MockGitHub::default();
    let app = merge_app_on(
        Arc::clone(&github),
        red_ci::any_round_node_order,
        None,
        Some(remote.path().to_owned()),
    );
    app.scope(async || {
        let s = state(&app).await;
        let task = base_updates::approved(&s, &github, &remote).await;
        red_ci::repeated(
            task,
            61,
            PENDING,
            &[red_ci::signature("probe", "tests::port")],
        )
        .await;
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
        denied(&app, &github, task, HELD).await;
        assert_eq!(
            base_updates::standing(task).await,
            (head.to_owned(), head.to_owned())
        );
        let asked = red_ci::question(&s, task).await;
        assert!(
            asked.contains("tests::port") && !asked.contains("odd failure"),
            "{asked}"
        );
    })
    .await;
}

const HELD: &str = "tasks.pr_merge.ci_repeated_failure";

/// Marks the repair of failure `test` as proven on the default branch.
async fn landed(test: &str, merge: &str) {
    db::sql(
        "UPDATE task_failure_repairs SET state = 'landed', merge_commit_sha = ?2, settled_at = ?3
         WHERE json_extract(signature, '$.identity') = ?1",
    )
    .unwrap()
    .bind(test)
    .bind(merge)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// Green CI, another head, a dependency group, a draft and a late callback all meet the same hold, and two failures need
/// both repairs.
#[tokio::test]
async fn shared_hold_survives_green_and_group_switch() {
    let github = MockGitHub::default();
    let app = merge_app_with(
        Arc::clone(&github),
        red_ci::any_round_node_order,
        Some(webhook::TRUSTED),
    );
    app.scope(async || {
        let s = state(&app).await;
        let tasks = webhook::feedback_group(&s, &github)
            .await
            .map(|(task, _)| task);
        let failure = |test: &str| red_ci::signature("probe", test);
        // Two failures, found on two heads.
        red_ci::repeated(tasks[0], 61, PENDING, &[failure("tests::one")]).await;
        red_ci::repeated(tasks[0], 61, HEAD, &[failure("tests::two")]).await;
        red_ci::repeated(tasks[1], 62, PENDING, &[failure("tests::one")]).await;
        github.lock().unwrap().pulls.get_mut(&63).unwrap()["draft"] = json!(true);
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let refused = async |task: i64, number: u64| {
            tick().await;
            assert_eq!(admission_refusal(&s, task).await, HELD);
            let op = run(&app, &*queue, task, number).await;
            assert_eq!(op.error_code.as_deref(), Some(HELD));
            assert!(enqueues(&github).is_empty() && merges(&github).is_empty());
        };

        // The same head is green, and another approved head is too.
        refused(tasks[0], 61).await;
        refused(tasks[1], 62).await;
        approve(tasks[0], MOVED).await;
        publication(tasks[0], 61, MOVED).await;
        db::sql("UPDATE task_workflows SET state = json_set(state, '$.step', json(?2)) WHERE task_id = ?1")
            .unwrap()
            .bind(tasks[0])
            .bind(json!({"Approved": MOVED}).to_string())
            .statement()
            .await
            .unwrap();
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
            github.moved_green = true;
        }
        refused(tasks[0], 61).await;
        // A late failure of the earlier head changes nothing and wakes nobody.
        webhook::deliver_signed(&s, "check_run", &webhook::check_run(HEAD, "failure"))
            .await;
        assert!(webhook::repairs(&s, tasks[0]).await.is_empty());

        let path = format!("/api/v1/tasks/{}/start", tasks[0]);
        let (status, body) = call(&s, Method::POST, &path, Some(json!({"guidance": "Fix it here"}))).await;
        assert_eq!((status, &body["error"]["code"]), (StatusCode::CONFLICT, &json!("tasks.guidance_unused")), "{body}");

        // Both sides show the link, in the list as well.
        let owners = red_ci::failure_repairs().await;
        assert_eq!(owners.len(), 2, "{owners:?}");
        let asked = red_ci::question(&s, tasks[0]).await;
        for (test, owner, _) in &owners {
            let link = format!("(orbit://task/{}) repairs it", owner.unwrap());
            assert!(asked.contains(test) && asked.contains(&link), "{asked}");
        }
        let brief = red_ci::task_brief(&s, owners[0].1.unwrap()).await["brief"].clone();
        assert!(brief.as_str().unwrap().contains("/pull/61") && brief.as_str().unwrap().contains("/pull/62"));
        let listed = async |task: i64| {
            let (_, body) = call(&s, Method::GET, "/api/v1/tasks?view=summary", None).await;
            let rows = body["data"].as_array().unwrap().clone();
            rows.into_iter().find(|row| row["id"] == task).unwrap()
        };
        let row = listed(tasks[0]).await;
        assert_eq!((&row["problem"], &row["last_admission_refusal"]), (&Value::Null, &json!(HELD)));
        assert_eq!(row["attention"]["message"], asked);

        // In a group neither is admitted, also once the one ahead merged.
        register(&app, &tasks[..2]).await.unwrap();
        assert!(advance(&app, tasks[0]).await.is_none());
        close(&github, 61, true);
        assert!(advance(&app, tasks[1]).await.is_none());
        assert_eq!(admission_refusal(&s, tasks[1]).await, HELD);
        db::sql("DELETE FROM task_dependency_merges").unwrap().statement().await.unwrap();

        // Neither does the join of a managed draft with green CI make it ready.
        managed_draft(tasks[1], HEAD, DraftReview::Received).await;
        {
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&62).unwrap();
            pull["draft"] = json!(true);
            pull["mergeable"] = json!(true);
        }
        tick().await;
        tick().await;
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        github.lock().unwrap().pulls.get_mut(&62).unwrap()["draft"] = json!(false);

        // One repair landed in this head: the other failure still holds it.
        {
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&61).unwrap();
            pull["state"] = json!("open");
            pull["merged"] = json!(false);
            github.contains = vec![(GROUP.to_owned(), MOVED.to_owned())];
        }
        landed("tests::one", GROUP).await;
        refused(tasks[0], 61).await;
        let asked = red_ci::question(&s, tasks[0]).await;
        assert!(!asked.contains("tests::one") && asked.contains("tests::two"), "{asked}");
        // The repair of the other one ends without landing: the problem shows at once.
        db::sql("UPDATE tasks SET status = 'cancelled', ended_at = updated_at WHERE id = ?1")
            .unwrap()
            .bind(owners[1].1.unwrap())
            .statement()
            .await
            .unwrap();
        assert_eq!(listed(tasks[0]).await["problem"]["cause"], "Unrelated check still fails");
        refused(tasks[0], 61).await;
        landed("tests::two", GROUP).await;
        tick().await;
        for op in operations("tasks.pr_merge").await {
            settled(&app, op.id, tasks[0]).await;
        }
        assert_eq!(enqueues(&github), [61]);
        assert!(red_ci::question(&s, tasks[0]).await.is_empty());
    })
    .await;
}
