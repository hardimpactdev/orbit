//! The level-triggered pull request reconciler (`task/publish-and-merge`): signed deliveries and the periodic tick read
//! the live pull request, admit only trusted authors' pull requests without a task, keep a red head's veto and a manual
//! dequeue until a new head, and recover from dropped webhooks.

use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};

use super::base_updates::{self, Remote};
use super::merge_queue::{enqueues, merges, no_writes, published, tick_operation};
use super::webhook::{
    SECRET, admission_refusal, conflict_node_order, conflict_task, deliver_signed, operations,
};
use super::*;

/// `nckrtl`, whose own pull requests count as reviewed.
pub(super) fn owner() -> Value {
    json!({"id": 18_613_261, "login": "nckrtl", "type": "User"})
}

fn alice() -> Value {
    json!({"id": 19, "login": "alice", "type": "User"})
}

/// A pull request no task published, from branch `feature` to `main`, opened by `user`.
pub(super) fn standalone(number: u64, user: Value) -> Value {
    let mut pull = pull_json(number, "feature");
    pull["user"] = user;
    pull
}

fn opened(number: u64, head: &str) -> Value {
    json!({"action": "opened", "pull_request": {"number": number, "head": {"sha": head}}})
}

fn dequeued(number: u64, head: &str, reason: &str) -> Value {
    json!({"action": "dequeued", "reason": reason, "pull_request": {"number": number, "head": {"sha": head}}})
}

async fn handled(s: &TestState, event: &str, payload: &Value) -> Value {
    deliver_signed(s, event, payload).await["data"]["handled"].clone()
}

/// A Project on GitHub through the App, with Tasks on, `auto_merge` on and `main` as its default branch.
pub(super) async fn auto_merge_project(s: &TestState) -> i64 {
    let project = create_project(s).await;
    record_serving().await;
    enable_tasks(s).await;
    store_app_with_secret(TEST_KEY, Some(SECRET)).await;
    let (status, body) =
        patch_project(s, json!({"auto_merge": "on", "default_branch": "main"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    project
}

/// Run one reconciliation and wait for its merge operations before inspecting or changing GitHub.
/// A test can hold a task lock across the tick, so it settles other background work after releasing it.
pub(super) async fn tick() {
    let tasks = crate::extensions::registry().find("tasks").unwrap();
    let [_, _, reconcile, ..] = tasks.scheduled_work() else {
        panic!("Tasks schedules pull request reconciliation third");
    };
    crate::extensions::schedule::tick("tasks", reconcile)
        .await
        .unwrap();
    wait_operations(&["tasks.pr_merge"]).await;
}

pub(super) async fn wait_operations(kinds: &[&str]) {
    let host = laravel::resolve::<dyn Host>().await.unwrap();
    for &kind in kinds {
        for op in operations(kind).await {
            host.wait_operation(op.id, Duration::from_secs(5))
                .await
                .unwrap();
        }
    }
}

async fn pull_state(column: &str) -> Option<String> {
    // The query outlives the call; a test may leak it.
    let query = format!("SELECT {column} FROM task_pull_state WHERE pull_request = 76").leak();
    db::sql(query)
        .unwrap()
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten()
}

#[tokio::test]
async fn a_trusted_authors_own_pull_request_is_queued_on_green_ci_without_a_task() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        auto_merge_project(&s).await;
        {
            let mut github = github.lock().unwrap();
            github.pulls.insert(70, standalone(70, owner()));
            let mut draft = standalone(71, owner());
            draft["draft"] = json!(true);
            github.pulls.insert(71, draft);
            let mut release = standalone(72, owner());
            release["base"]["ref"] = json!("release");
            github.pulls.insert(72, release);
            let mut fork = standalone(73, owner());
            fork["head"]["repo"] = json!({"id": 2, "full_name": "nckrtl/probe-project"});
            github.pulls.insert(73, fork);
            github.pulls.insert(74, standalone(74, alice()));
            // The display name and login never count: only the account ID does.
            github.pulls.insert(
                75,
                standalone(75, json!({"id": 20, "login": "nckrtl", "type": "User"})),
            );
        }
        for number in 71..=75 {
            assert_eq!(
                handled(&s, "pull_request", &opened(number, HEAD)).await,
                "ignored",
                "{number}"
            );
        }
        assert!(github.lock().unwrap().queued.is_empty());

        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        assert_eq!(
            handled(&s, "pull_request", &opened(70, HEAD)).await,
            "ignored"
        );
        assert_eq!(github.lock().unwrap().ci_reads, 0);
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "on"})).await.0,
            StatusCode::OK
        );

        // Reviewed locally: no GitHub approval is posted, the fixture has no route for one.
        assert_eq!(
            handled(&s, "pull_request", &opened(70, HEAD)).await,
            "scheduled"
        );
        assert_eq!(github.lock().unwrap().queued, [70]);
        // A duplicate delivery or a tick finds it queued.
        assert_eq!(
            handled(&s, "pull_request", &opened(70, HEAD)).await,
            "ignored"
        );
        tick().await;
        assert_eq!(github.lock().unwrap().queued, [70]);
    })
    .await;
}

#[tokio::test]
async fn a_github_app_pull_request_without_a_task_needs_a_trusted_approval_of_its_exact_head() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        auto_merge_project(&s).await;
        github.lock().unwrap().pulls.insert(77, standalone(77, app_bot()));
        let review = |user: Value, state: &str, commit: &str| {
            json!({"user": user, "state": state, "commit_id": commit})
        };
        for reviews in [
            json!([]),
            json!([review(alice(), "APPROVED", HEAD)]),
            json!([review(owner(), "APPROVED", MOVED)]),
            json!([review(owner(), "APPROVED", HEAD), review(owner(), "DISMISSED", HEAD)]),
        ] {
            github.lock().unwrap().reviews.insert(77, reviews.clone());
            assert_eq!(handled(&s, "pull_request", &opened(77, HEAD)).await, "ignored", "{reviews}");
        }
        assert!(github.lock().unwrap().queued.is_empty());

        github
            .lock()
            .unwrap()
            .reviews
            .insert(77, json!([review(owner(), "APPROVED", HEAD)]));
        assert_eq!(handled(&s, "pull_request", &opened(77, HEAD)).await, "scheduled");
        assert_eq!(github.lock().unwrap().queued, [77]);
    })
    .await;
}

#[tokio::test]
async fn queue_reentry_needs_live_membership_even_after_an_enqueue_or_group_delivery() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        auto_merge_project(&s).await;
        github.lock().unwrap().pulls.insert(76, standalone(76, owner()));
        let enqueue = json!({"action": "enqueued", "pull_request":{"number":76,"head":{"sha":HEAD}}});
        let mut group = json!({"merge_group":{"head_ref":"refs/heads/gh-readonly-queue/main/pr-76-0123",
            "base_ref":"refs/heads/main", "head_sha":GROUP}});
        for reason in ["MANUAL", "CI_FAILURE", "CI_TIMEOUT", "dequeued"] {
            github.lock().unwrap().queued.clear();
            if reason == "dequeued" {
                group["action"] = json!("destroyed");
                group["reason"] = json!("dequeued");
                handled(&s, "merge_group", &group).await;
            } else {
                handled(&s, "pull_request", &dequeued(76, HEAD, reason)).await;
            }
            group["action"] = json!("checks_requested");
            handled(&s, "pull_request", &enqueue).await;
            handled(&s, "merge_group", &group).await;
            assert_eq!(pull_state("dequeued_reason").await.as_deref(), Some(reason));
            assert!(github.lock().unwrap().queued.is_empty());
            github.lock().unwrap().queued.push(76);
            handled(&s, "pull_request", &enqueue).await;
            assert_eq!(pull_state("dequeued_sha").await, None);
            assert_eq!(pull_state("dequeued_group_sha").await, None);
            assert_eq!(github.lock().unwrap().queued, [76]);
            assert!(enqueues(&github).is_empty());
        }
    }).await;
}

#[tokio::test]
async fn dequeues_and_red_checks_hold_a_head_until_a_new_commit() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        auto_merge_project(&s).await;
        github.lock().unwrap().pulls.insert(76, standalone(76, owner()));

        // Taken out of the queue by hand: the same head stays out, also at the next tick.
        assert_eq!(handled(&s, "pull_request", &dequeued(76, HEAD, "MANUAL")).await, "ignored");
        let destroyed = json!({"action": "destroyed", "reason": "dequeued", "merge_group": {
            "head_ref": "refs/heads/gh-readonly-queue/main/pr-76-0123", "base_ref": "refs/heads/main",
            "head_sha": BASE
        }});
        assert_eq!(handled(&s, "merge_group", &destroyed).await, "ignored");
        assert_eq!(pull_state("dequeued_reason").await.as_deref(), Some("MANUAL"));
        assert_eq!(pull_state("dequeued_group_sha").await.as_deref(), Some(BASE));
        tick().await;
        assert!(github.lock().unwrap().queued.is_empty());

        // A new head is queued once green.
        {
            let mut github = github.lock().unwrap();
            github.moved_green = true;
            github.pulls.get_mut(&76).unwrap()["head"]["sha"] = json!(MOVED);
        }
        let synchronize = json!({"action": "synchronize", "pull_request": {"number": 76, "head": {"sha": MOVED}}});
        assert_eq!(handled(&s, "pull_request", &synchronize).await, "scheduled");
        assert_eq!(github.lock().unwrap().queued, [76]);
        assert_eq!(pull_state("dequeued_reason").await, None);

        // Evicted for red CI: held, though its own checks are green.
        github.lock().unwrap().queued.clear();
        assert_eq!(handled(&s, "pull_request", &dequeued(76, MOVED, "CI_FAILURE")).await, "ignored");
        assert_eq!(pull_state("failed_check").await.as_deref(), Some("merge_queue"));
        tick().await;
        assert!(github.lock().unwrap().queued.is_empty());

        // A red check named by its webhook is kept as evidence, and a rerun green before the read admits the head.
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&76).unwrap()["head"]["sha"] = json!(HEAD);
        }
        let red = json!({"action": "completed", "check_run": {
            "head_sha": HEAD, "conclusion": "failure", "id": 9, "name": "lint",
            "details_url": "https://github.com/acme/probe-project/actions/runs/31/job/32",
            "pull_requests": [{"number": 76}]
        }});
        assert_eq!(handled(&s, "check_run", &red).await, "scheduled");
        assert_eq!(pull_state("failed_check").await.as_deref(), Some("lint"));
        let run: Option<i64> = db::sql("SELECT failed_run_id FROM task_pull_state WHERE pull_request = 76")
            .unwrap()
            .scalar()
            .await
            .unwrap();
        assert_eq!(run, Some(31));
        assert_eq!(github.lock().unwrap().queued, [76]);
        tick().await;
        assert_eq!(github.lock().unwrap().queued, [76]);
    })
    .await;
}

/// A red commit status names no pull request, yet is recorded on the open pull request at its head as evidence, while a
/// head green again before any read is admitted; a late failure of an earlier head never replaces the live head's;
/// closing and reopening the same head keeps its evidence, and reopening ends a manual dequeue's hold.
#[tokio::test]
async fn statuses_late_failures_and_reopening_keep_the_evidence_of_the_live_head() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        auto_merge_project(&s).await;
        github.lock().unwrap().pulls.insert(76, standalone(76, owner()));

        // GitHub's own read is green throughout: only the delivery shows the failure.
        let red = json!({"state": "failure", "sha": HEAD, "context": "test"});
        assert_eq!(handled(&s, "status", &red).await, "scheduled");
        assert_eq!(pull_state("failed_sha").await.as_deref(), Some(HEAD));
        assert_eq!(pull_state("failed_check").await.as_deref(), Some("test"));
        assert_eq!(github.lock().unwrap().queued, [76]);
        github.lock().unwrap().queued.clear();

        // A late failure of an earlier head neither replaces nor clears the live head's evidence.
        let late = json!({"action": "completed", "check_run": {
            "head_sha": MOVED, "conclusion": "failure", "id": 3, "name": "old",
            "pull_requests": [{"number": 76}]
        }});
        handled(&s, "check_run", &late).await;
        assert_eq!(pull_state("failed_sha").await.as_deref(), Some(HEAD));
        assert_eq!(pull_state("failed_check").await.as_deref(), Some("test"));
        github.lock().unwrap().queued.clear();

        // Closed unmerged and reopened on the same green head: queued, its evidence kept.
        github.lock().unwrap().pulls.get_mut(&76).unwrap()["state"] = json!("closed");
        assert_eq!(handled(&s, "pull_request", &opened(76, HEAD)).await, "ignored");
        github.lock().unwrap().pulls.get_mut(&76).unwrap()["state"] = json!("open");
        let reopened = |head: &str| {
            json!({"action": "reopened", "pull_request": {"number": 76, "head": {"sha": head}}})
        };
        assert_eq!(handled(&s, "pull_request", &reopened(HEAD)).await, "scheduled");
        assert_eq!(pull_state("failed_check").await.as_deref(), Some("test"));
        assert_eq!(github.lock().unwrap().queued, [76]);
        github.lock().unwrap().queued.clear();

        // A manual dequeue of a new head holds it until the pull request is reopened.
        {
            let mut github = github.lock().unwrap();
            github.moved_green = true;
            github.pulls.get_mut(&76).unwrap()["head"]["sha"] = json!(MOVED);
        }
        assert_eq!(handled(&s, "pull_request", &dequeued(76, MOVED, "MANUAL")).await, "ignored");
        assert_eq!(pull_state("failed_sha").await, None);
        assert!(github.lock().unwrap().queued.is_empty());
        assert_eq!(handled(&s, "pull_request", &reopened(MOVED)).await, "scheduled");
        assert_eq!(github.lock().unwrap().queued, [76]);
    })
    .await;
}

pub(super) fn merge_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
        rpc::kind::TASK_METRICS => Ok(json!({"usage":{"Err":""}, "line_diff":{"Err":""}})),
        action::INSTANCE_TASK_MERGE_BASE | action::INSTANCE_CHECK | rpc::kind::TASK_TURN => {
            node_order(kind, params)
        }
        _ => Ok(json!({})),
    }
}

pub(super) async fn merged_at(task: i64) -> Option<String> {
    db::sql("SELECT merged_at FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten()
}

#[tokio::test]
async fn the_tick_admits_a_green_task_pull_request_and_ends_a_task_whose_merge_webhook_was_dropped()
{
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), merge_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let project = auto_merge_project(&s).await;
        let (task, _) = task(project, BRANCH, SERVING_NODE).await;
        publication(task, 61, HEAD).await;
        github
            .lock()
            .unwrap()
            .pulls
            .insert(61, pull_json(61, BRANCH));
        github
            .lock()
            .unwrap()
            .pulls
            .insert(70, standalone(70, owner()));

        // No webhook arrived: the tick queues both, once.
        tick().await;
        let op = operations("tasks.pr_merge").await.pop().unwrap();
        assert_eq!(
            settled(&app, op.id, task).await.status,
            db::Status::Succeeded
        );
        let mut queued = github.lock().unwrap().queued.clone();
        queued.sort_unstable();
        assert_eq!(queued, [61, 70]);
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        tick().await;
        assert_eq!(operations("tasks.pr_merge").await.len(), 1);

        // Its merge into another branch is not the task's end.
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        {
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&61).unwrap();
            pull["state"] = json!("closed");
            pull["merged"] = json!(true);
            pull["merged_at"] = json!(Utc::now());
            pull["base"]["ref"] = json!("release");
        }
        tick().await;
        crate::extensions::settle_background().await;
        assert_eq!(merged_at(task).await, None);
        assert!(operations("tasks.complete").await.is_empty());

        // Its merge into the default branch ends it, without `auto_merge`.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["base"]["ref"] = json!("main");
        tick().await;
        assert!(merged_at(task).await.is_some());
        crate::extensions::settle_background().await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let end = loop {
            if let Some(end) = operations("tasks.complete").await.pop() {
                break end;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the merged task never ended"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        settled(&app, end.id, task).await;
    })
    .await;
}

#[tokio::test]
async fn an_unknown_mergeability_waits_for_the_next_read_and_a_conflict_dequeue_starts_the_round() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(SECRET)).await;
        github.lock().unwrap().known.insert(HEAD, "pending");

        // GitHub has not computed mergeability: nothing starts, and no timer reads it again.
        tick().await;
        crate::extensions::settle_background().await;
        assert!(operations("tasks.resolve_conflicts").await.is_empty());
        assert!(s.bus.agent().unwrap().runs().is_empty());

        // The queue evicted it for a conflict: the delivery reads the pull request and starts the round.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        assert_eq!(
            handled(&s, "pull_request", &dequeued(61, HEAD, "MERGE_CONFLICT")).await,
            "scheduled"
        );
        let op = operations("tasks.resolve_conflicts").await.remove(0);
        assert_eq!(
            settled(&app, op.id, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.conflict");
        // A duplicate delivery and the next tick find the saved round.
        assert_eq!(
            handled(&s, "pull_request", &dequeued(61, HEAD, "MERGE_CONFLICT")).await,
            "ignored"
        );
        tick().await;
        assert_eq!(operations("tasks.resolve_conflicts").await.len(), 1);
    })
    .await;
}

/// The tick spends the App's GitHub rate limit sparingly: one token for the pass, one read of the App bot, and on a pull
/// request whose CI still runs only its own read and its CI, never a conflict read or a second read for admission.
#[tokio::test]
async fn a_tick_reads_each_pending_task_pull_request_once_and_mints_and_reads_the_bot_once() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let project = auto_merge_project(&s).await;
        let mut tasks = Vec::new();
        for number in [81, 82, 83] {
            let branch = format!("task-{number}-d3b88a7cb0954fe7adfe94c539c4aec2");
            let (task, _) = task(project, &branch, SERVING_NODE).await;
            publication(task, number, PENDING).await;
            let mut pull = pull_json(number, &branch);
            pull["head"]["sha"] = json!(PENDING);
            github.lock().unwrap().pulls.insert(number, pull);
            tasks.push(task);
        }
        requests(&github);

        let per_pull = |number: u64| {
            [
                format!("GET /repos/acme/probe-project/pulls/{number}"),
                format!("GET /repos/acme/probe-project/commits/{PENDING}/check-runs"),
                format!("GET /repos/acme/probe-project/commits/{PENDING}/status"),
                "GET /repos/acme/probe-project/rules/branches/main".to_owned(),
                "GET /repos/acme/probe-project/branches/main".to_owned(),
            ]
        };
        let pass = |first: bool| {
            let mut expected = Vec::new();
            if first {
                expected.push("GET /repos/acme/probe-project/installation".to_owned());
                expected.push("POST /app/installations/5/access_tokens".to_owned());
            }
            for (index, number) in [81, 82, 83].into_iter().enumerate() {
                let mut reads = per_pull(number).to_vec();
                if index == 0 {
                    reads.push("GET /users/orbit-acme[bot]".to_owned());
                }
                expected.extend(reads);
            }
            expected.push("GET /repos/acme/probe-project/pulls".to_owned());
            expected
        };
        tick().await;
        let mut first = requests(&github);
        first.sort();
        let mut expected = pass(true);
        expected.sort();
        assert_eq!(first, expected, "the first pass");
        for &task in &tasks {
            assert_eq!(
                admission_refusal(&s, task).await,
                "tasks.pr_merge.ci_not_green"
            );
        }
        // The next pass reuses the cached token.
        tick().await;
        let mut second = requests(&github);
        second.sort();
        let mut expected = pass(false);
        expected.sort();
        assert_eq!(second, expected, "the second pass");

        // Merge-queue access is cached: asking again mints nothing.
        let host = app.resolve::<dyn Host>().await;
        let access = host.github_queue_access(project).await.unwrap();
        assert_eq!(access.token.expose(), TOKEN);
        assert_eq!(access.app_slug, "orbit-acme");
        assert_eq!(access.repository, "acme/probe-project");
        assert!(requests(&github).is_empty());

        // A passing job reads nothing; a failed one still does, and so does its suite.
        let job = |conclusion: &str| {
            json!({"action": "completed", "check_run": {
                "head_sha": PENDING, "conclusion": conclusion, "pull_requests": [{"number": 81}]
            }})
        };
        for conclusion in ["success", "skipped", "neutral"] {
            assert_eq!(handled(&s, "check_run", &job(conclusion)).await, "ignored");
        }
        assert!(requests(&github).is_empty());
        handled(&s, "check_run", &job("failure")).await;
        assert!(!requests(&github).is_empty());
        let suite = json!({"action": "completed", "check_suite": {
            "head_sha": PENDING, "conclusion": "success", "pull_requests": [{"number": 81}]
        }});
        handled(&s, "check_suite", &suite).await;
        assert!(!requests(&github).is_empty());
    })
    .await;
}

/// GitHub revokes the cached merge-queue token: Tasks mints a new one once and keeps the red check its webhook named
/// as evidence, although GitHub already shows the rerun green and queues the head. A new token refused again fails the
/// read after one retry, without a loop.
#[tokio::test]
async fn a_refused_merge_queue_token_is_minted_again_once_and_the_named_failure_is_kept() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let project = auto_merge_project(&s).await;
        let branch = "task-76-d3b88a7cb0954fe7adfe94c539c4aec2";
        let (task, _) = task(project, branch, SERVING_NODE).await;
        publication(task, 76, HEAD).await;
        github
            .lock()
            .unwrap()
            .pulls
            .insert(76, pull_json(76, branch));
        let host = app.resolve::<dyn Host>().await;
        assert_eq!(
            host.github_queue_access(project)
                .await
                .unwrap()
                .token
                .expose(),
            TOKEN
        );
        github.lock().unwrap().revoked.push(TOKEN);
        requests(&github);
        let count =
            |requests: &[String], line: &str| requests.iter().filter(|l| *l == line).count();
        let mint = "POST /app/installations/5/access_tokens";
        let read = "GET /repos/acme/probe-project/pulls/76";

        let red = json!({"action": "completed", "check_run": {
            "head_sha": HEAD, "conclusion": "failure", "id": 9, "name": "lint",
            "pull_requests": [{"number": 76}]
        }});
        assert_eq!(handled(&s, "check_run", &red).await, "scheduled");
        // Admission reads the pull request once more before it queues the head.
        let delivered = requests(&github);
        assert_eq!(
            (count(&delivered, mint), count(&delivered, read)),
            (1, 3),
            "{delivered:#?}"
        );
        assert_eq!(
            host.github_queue_access(project)
                .await
                .unwrap()
                .token
                .expose(),
            REFRESHED
        );
        assert_eq!(pull_state("failed_check").await.as_deref(), Some("lint"));
        let first: Option<(String, Option<String>)> =
            db::sql("SELECT outcome, first_check FROM task_first_ci WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .select_one()
                .await
                .unwrap()
                .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()));
        assert_eq!(first, Some(("failed".to_owned(), Some("lint".to_owned()))));
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        tick().await;
        assert_eq!(count(&requests(&github), mint), 0);
        assert_eq!(github.lock().unwrap().queued, [76]);

        // The new token refused too: each read is sent again once, then fails.
        github.lock().unwrap().revoked.push(REFRESHED);
        tick().await;
        let refused = requests(&github);
        assert_eq!(
            (count(&refused, mint), count(&refused, read)),
            (2, 2),
            "{refused:#?}"
        );
        assert_eq!(github.lock().unwrap().queued, [76]);
    })
    .await;
}

async fn complete(s: &TestState, task: i64, body: Option<Value>) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        &format!("/api/v1/tasks/{task}/complete"),
        body,
    )
    .await
}

async fn merge_evidence(task: i64) -> (Option<String>, Option<String>, Option<String>, String) {
    let row =
        db::sql("SELECT merged_at, merge_commit_sha, archived_at, status FROM tasks WHERE id = ?1")
            .unwrap()
            .bind(task)
            .select_one()
            .await
            .unwrap()
            .unwrap();
    (
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
        row.try_get(3).unwrap(),
    )
}

/// `task:complete` with no merged webhook on an `auto_merge: on` Project (`task/complete`): an open or closed-unmerged
/// pull request is refused with `tasks.not_merged`, `force` included, and GitHub that cannot be read refuses with
/// `503`; nothing starts. Once GitHub shows the pull request merged, `task:complete` records the merge and its commit
/// before the teardown and ends the task as `tasks.complete`, never archived; a repeat needs no GitHub. A late merged
/// delivery, delivered twice, ends nothing again.
#[tokio::test]
async fn task_complete_confirms_a_dropped_merge_webhook_live_and_refuses_an_unmerged_pull_request()
{
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), merge_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let project = auto_merge_project(&s).await;
        db::insert_node(BUILD_NODE, "10.44.0.42", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        let node = s.bus.agent().unwrap();
        db::record_seal_key(BUILD_NODE, &node.seal_key(BUILD_NODE))
            .await
            .unwrap();
        let (task, instance) = task(project, BRANCH, BUILD_NODE).await;
        assert!(crate::presence::test_seen(BUILD_NODE, "0.1.0", Utc::now()).await.unwrap());
        publication(task, 61, HEAD).await;
        github.lock().unwrap().pulls.insert(61, pull_json(61, BRANCH));

        // Open, then closed without a merge: never taken for merged, forced or not.
        for closed in [false, true] {
            if closed {
                close(&github, 61, false);
            }
            for body in [None, Some(json!({"force": true}))] {
                let (status, body) = complete(&s, task, body).await;
                assert_eq!(
                    (status, code(&body)),
                    (StatusCode::CONFLICT, "tasks.not_merged"),
                    "{body}"
                );
            }
        }
        // GitHub cannot be read: fail closed.
        github.lock().unwrap().pull_fails = true;
        let (status, body) = complete(&s, task, Some(json!({"force": true}))).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::SERVICE_UNAVAILABLE, "github.unavailable"),
            "{body}"
        );
        github.lock().unwrap().pull_fails = false;
        assert!(operations("tasks.complete").await.is_empty());
        assert_eq!(merge_evidence(task).await.0, None);
        assert!(instances::get(instance).await.unwrap().is_some());

        // Merged into `main`; its webhook was dropped.
        let merge_commit = "1234567890abcdef1234567890abcdef12345678";
        {
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&61).unwrap();
            pull["merged"] = json!(true);
            pull["merged_at"] = json!(Utc::now());
            pull["merge_commit_sha"] = json!(merge_commit);
        }
        let (status, body) = complete(&s, task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], "tasks.complete", "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        let done = settled(&app, id, task).await;
        assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
        let (merged_at, recorded_commit, archived_at, status) = merge_evidence(task).await;
        assert!(merged_at.is_some());
        assert_eq!(recorded_commit.as_deref(), Some(merge_commit));
        assert_eq!(archived_at, None, "completion never archives");
        assert_eq!(status, "completed");
        assert!(instances::get(instance).await.unwrap().is_none());

        // Repeated with `force` while GitHub is down: the recorded merge admits it, and it keeps the evidence.
        github.lock().unwrap().pull_fails = true;
        let (status, body) = complete(&s, task, Some(json!({"force": true}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], "tasks.complete", "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        let done = settled(&app, id, task).await;
        assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
        let (merged_again, recorded_commit, archived_at, _) = merge_evidence(task).await;
        assert_eq!(merged_again, merged_at);
        assert_eq!(recorded_commit.as_deref(), Some(merge_commit));
        assert_eq!(archived_at, None);

        // The merged delivery arrives late, twice: the ended task is left alone.
        github.lock().unwrap().pull_fails = false;
        let payload = json!({
            "action": "closed", "repository": {"full_name": "acme/probe-project"},
            "pull_request": {"number": 61, "head": {"sha": HEAD}, "base": {"ref": "main", "sha": BASE},
                             "merged": true, "merged_at": Utc::now(), "merge_commit_sha": merge_commit}
        });
        for _ in 0..2 {
            deliver_signed(&s, "pull_request", &payload).await;
        }
        crate::extensions::settle_background().await;
        assert_eq!(operations("tasks.complete").await.len(), 2);
        assert_eq!(merge_evidence(task).await.0, merged_at);
    })
    .await;
}

/// `task:complete` on an `auto_merge: off` Project (`task/complete`): a draft or closed-unmerged pull request is
/// refused with `tasks.not_ready`, `force` included, and GitHub that cannot be read refuses with `503`. An open ready
/// (non-draft) pull request completes the task immediately without `merged_at` and destroys its task Instance.
#[tokio::test]
async fn task_complete_on_auto_merge_off_completes_ready_pr_and_refuses_draft_or_closed() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), merge_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let project = auto_merge_project(&s).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        db::insert_node(BUILD_NODE, "10.44.0.42", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        let node = s.bus.agent().unwrap();
        db::record_seal_key(BUILD_NODE, &node.seal_key(BUILD_NODE))
            .await
            .unwrap();
        let (task, instance) = task(project, BRANCH, BUILD_NODE).await;
        assert!(
            crate::presence::test_seen(BUILD_NODE, "0.1.0", Utc::now())
                .await
                .unwrap()
        );
        publication(task, 61, HEAD).await;
        let mut pull = pull_json(61, BRANCH);
        pull["draft"] = json!(true);
        github.lock().unwrap().pulls.insert(61, pull);

        // Draft, then closed without a merge: never taken for ready, forced or not.
        for closed in [false, true] {
            if closed {
                close(&github, 61, false);
            }
            for body in [None, Some(json!({"force": true}))] {
                let (status, body) = complete(&s, task, body).await;
                assert_eq!(
                    (status, code(&body)),
                    (StatusCode::CONFLICT, "tasks.not_ready"),
                    "{body}"
                );
            }
        }
        // GitHub cannot be read: fail closed.
        github.lock().unwrap().pull_fails = true;
        let (status, body) = complete(&s, task, Some(json!({"force": true}))).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::SERVICE_UNAVAILABLE, "github.unavailable"),
            "{body}"
        );
        github.lock().unwrap().pull_fails = false;
        assert!(operations("tasks.complete").await.is_empty());
        assert!(instances::get(instance).await.unwrap().is_some());

        // Open and ready (non-draft): completes without `merged_at` and destroys the Instance.
        github
            .lock()
            .unwrap()
            .pulls
            .insert(61, pull_json(61, BRANCH));
        let (status, body) = complete(&s, task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], "tasks.complete", "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        let done = settled(&app, id, task).await;
        assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
        let (merged_at, recorded_commit, archived_at, status) = merge_evidence(task).await;
        assert_eq!(merged_at, None);
        assert_eq!(recorded_commit, None);
        assert_eq!(archived_at, None);
        assert_eq!(status, "completed");
        assert!(instances::get(instance).await.unwrap().is_none());
    })
    .await;
}

const CI: &str = "tasks.pr_merge.ci_not_green";

/// A task's approved pull request 61, [`published`] and mergeable without a queue, on a repository without any CI.
async fn without_ci(s: &TestState, github: &MockGitHub) -> i64 {
    let task = published(s, github).await;
    github.lock().unwrap().silent = true;
    task
}

/// Turns [`without_ci`]'s pull request back into Orbit's own draft, reviewed and with no hosted evidence left to wait for.
async fn reviewed_draft(github: &MockGitHub, task: i64) {
    github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(task)
        .bind(
            json!({"work": task, "step": {"Approved": HEAD},
                "orchestration": {"implementer_agent": "per_subtask", "reviewer_agent": "per_task_group"}})
            .to_string(),
        )
        .statement()
        .await
        .unwrap();
    managed_draft(task, HEAD, DraftReview::Received).await;
}

/// One tick, until every admission it started ended.
async fn pass(app: &Application, task: i64) {
    tick().await;
    crate::extensions::settle_background().await;
    crate::api::tests::task_settled(app, task).await;
}

fn trees(github: &MockGitHub) -> Vec<String> {
    requests(github)
        .iter()
        .filter_map(|line| line.strip_prefix("GET /repos/acme/probe-project/git/trees/"))
        .map(str::to_owned)
        .collect()
}

async fn execute(statement: &'static str) {
    db::sql(statement).unwrap().statement().await.unwrap();
}

#[tokio::test]
async fn a_reviewed_draft_without_ci_becomes_ready_and_merges_only_with_auto_merge() {
    for (auto_merge, queue) in [(true, false), (true, true), (false, false)] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            let task = without_ci(&s, &github).await;
            reviewed_draft(&github, task).await;
            github.lock().unwrap().no_merge_queue = !queue;
            if !auto_merge {
                db::insert_node(BUILD_NODE, "10.44.0.42", &["app-dev".into()], Utc::now())
                    .await
                    .unwrap();
                webhook::build_node_online(&s).await;
                db::sql("UPDATE instances SET node = ?1")
                    .unwrap()
                    .bind(BUILD_NODE)
                    .statement()
                    .await
                    .unwrap();
                let (status, body) = patch_project(&s, json!({"auto_merge": "off"})).await;
                assert_eq!(status, StatusCode::OK, "{body}");
            }
            requests(&github);
            pass(&app, task).await;
            assert_eq!(github.lock().unwrap().ready_calls, 1);
            let read = trees(&github);
            assert!(
                !read.is_empty() && read.iter().all(|sha| sha == HEAD),
                "{read:?}"
            );
            let refusal = admission_refusal(&s, task).await;
            assert_eq!(refusal, Value::Null);
            if !auto_merge {
                crate::extensions::settle_background().await;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                loop {
                    let (_, body) =
                        call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
                    if body["data"]["status"] == "completed"
                        && body["data"]["instance_id"].is_null()
                    {
                        assert_eq!(body["data"]["merged_at"], Value::Null, "{body}");
                        break;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "auto_merge: off task never completed after ready promotion: {body}"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            let merged = if auto_merge && !queue {
                vec![(61, HEAD.to_owned())]
            } else {
                vec![]
            };
            assert_eq!(merges(&github), merged);
            assert_eq!(enqueues(&github), if queue { vec![61] } else { vec![] });
            // Nothing passed, so nothing is recorded as the first CI result.
            let first: i64 = db::sql("SELECT count(*) FROM task_first_ci")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first, 0);
        })
        .await;
    }
}

#[tokio::test]
async fn a_ready_pull_request_without_ci_is_merged_or_queued_once() {
    let plan = json!({"message":
        "Upgrade to GitHub Pro or make this repository public to enable this feature."});
    for (queue, manual, rules) in [
        (false, false, None),
        (false, true, None),
        (true, false, None),
        (
            false,
            false,
            Some((StatusCode::FORBIDDEN, plan.to_string())),
        ),
        (
            true,
            true,
            Some((StatusCode::OK, r#"[{"type": "merge_queue"}]"#.to_owned())),
        ),
    ] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            let task = without_ci(&s, &github).await;
            {
                let mut github = github.lock().unwrap();
                github.no_merge_queue = !queue;
                github.rules = rules;
                // A directory of other files is no workflow.
                github.workflows.insert(HEAD.into(), vec!["README.md"]);
            }
            let op = if manual {
                let merge_queue = app.resolve::<dyn TaskMergeQueue>().await;
                run(&app, &*merge_queue, task, 61).await
            } else {
                tick_operation(&app, task).await
            };
            assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
            assert_eq!(trees(&github)[..3], [HEAD, GITHUB_TREE, WORKFLOWS_TREE]);
            if queue {
                assert_eq!(enqueues(&github), [61]);
                assert!(merges(&github).is_empty());
            } else {
                assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
                assert!(enqueues(&github).is_empty());
            }
        })
        .await;
    }
}

/// Whatever may still report a check, or leaves that unknown, keeps the head waiting for green CI, as a draft and once it
/// is ready. Without that one reason the same head goes on.
#[tokio::test]
async fn a_head_that_may_still_get_ci_or_needs_it_never_goes_without() {
    type Block = (&'static str, fn(&mut GitHub), Option<&'static str>, bool);
    fn rules(github: &mut GitHub, status: StatusCode, body: &Value) {
        github.rules = Some((status, body.to_string()));
    }
    fn reported(github: &mut GitHub, runs: &Value, statuses: &Value) {
        let count = |list: &Value| list.as_array().unwrap().len();
        github.check_page = Some(json!({"total_count": count(runs), "check_runs": runs}));
        github.status_page =
            Some(json!({"sha": HEAD, "total_count": count(statuses), "statuses": statuses}));
    }
    // Each with whether the trees are asked for at all.
    let blocks: [Block; 14] = [
        (
            "a workflow without a run",
            |gh| {
                gh.workflows.insert(HEAD.into(), vec!["ci.yml"]);
            },
            None,
            true,
        ),
        (
            "a truncated tree",
            |gh| gh.root_tree = Some((StatusCode::OK, json!({"tree": [], "truncated": true}))),
            None,
            true,
        ),
        (
            "a tree without access",
            |gh| gh.root_tree = Some((StatusCode::NOT_FOUND, json!({"message": "Not Found"}))),
            None,
            true,
        ),
        (
            "a failed tree read",
            |gh| gh.root_tree = Some((StatusCode::BAD_GATEWAY, json!({}))),
            None,
            true,
        ),
        (
            "a symlink for workflows",
            |gh| {
                let entry = json!([{"path": ".github", "type": "blob", "sha": BASE}]);
                gh.root_tree = Some((StatusCode::OK, json!({"tree": entry, "truncated": false})));
            },
            None,
            true,
        ),
        (
            "rules without access",
            |gh| {
                let body = json!({"message": "Resource not accessible by integration"});
                rules(gh, StatusCode::FORBIDDEN, &body);
            },
            None,
            false,
        ),
        (
            "rules not found",
            |gh| rules(gh, StatusCode::NOT_FOUND, &json!({"message": "Not Found"})),
            None,
            false,
        ),
        (
            "required workflows",
            |gh| rules(gh, StatusCode::OK, &json!([{"type": "workflows"}])),
            None,
            false,
        ),
        (
            "a required check",
            |gh| gh.required_checks = vec![json!({"context": "ci", "app_id": null})],
            None,
            false,
        ),
        (
            "a pending run",
            |gh| {
                let run = json!([{"name": "ci", "head_sha": HEAD, "status": "queued", "conclusion": null}]);
                reported(gh, &run, &json!([]));
            },
            None,
            false,
        ),
        (
            "a skipped run",
            |gh| {
                let run = json!([{"name": "ci", "head_sha": HEAD, "status": "completed", "conclusion": "skipped"}]);
                reported(gh, &run, &json!([]));
            },
            None,
            false,
        ),
        (
            "a pending status",
            |gh| {
                reported(
                    gh,
                    &json!([]),
                    &json!([{"context": "ci", "state": "pending"}]),
                )
            },
            None,
            false,
        ),
        (
            "a failed status",
            |gh| {
                reported(
                    gh,
                    &json!([]),
                    &json!([{"context": "ci", "state": "failure"}]),
                )
            },
            None,
            false,
        ),
        // The draft's own flag says no evidence is needed any more. The objectives still do.
        (
            "an objective that needs hosted CI",
            |_| {},
            Some(
                "UPDATE tasks SET objectives = json_set(objectives, '$[0].requires_hosted_ci', json('true'))",
            ),
            true,
        ),
    ];
    for (name, block, statement, asks) in blocks {
        for draft in [false, true] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let s = state(&app).await;
                let task = without_ci(&s, &github).await;
                if draft {
                    reviewed_draft(&github, task).await;
                }
                block(&mut github.lock().unwrap());
                if let Some(statement) = statement {
                    execute(statement).await;
                }
                requests(&github);
                pass(&app, task).await;
                no_writes(&github);
                assert_eq!(!trees(&github).is_empty(), asks, "{name}");
                if !draft {
                    assert_eq!(admission_refusal(&s, task).await, CI, "{name}");
                    let queue = app.resolve::<dyn TaskMergeQueue>().await;
                    let op = run(&app, &*queue, task, 61).await;
                    assert_eq!(op.error_code.as_deref(), Some(CI), "{name}");
                    no_writes(&github);
                }
                // A failure starts a repair, which has its own tests.
                if name == "a failed status" {
                    return;
                }
                {
                    let mut github = github.lock().unwrap();
                    github.workflows.clear();
                    github.root_tree = None;
                    github.rules = None;
                    github.required_checks.clear();
                    github.check_page = None;
                    github.status_page = None;
                }
                execute("UPDATE tasks SET objectives = json_remove(objectives, '$[0].requires_hosted_ci')")
                    .await;
                pass(&app, task).await;
                assert_eq!(merges(&github), [(61, HEAD.to_owned())], "{name}");
                assert_eq!(github.lock().unwrap().ready_calls, usize::from(draft), "{name}");
            })
            .await;
        }
    }
}

/// The carry's own record of hosted results still to be verified is enough to keep its head waiting, as a draft and once
/// it is ready. The objectives here ask for none.
#[tokio::test]
async fn a_carried_approval_with_hosted_results_pending_never_goes_without_ci() {
    for draft in [false, true] {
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
            base_updates::show(&github, head, "success");
            if draft {
                base_updates::delivered(&github, &remote, task, head).await;
            }
            // Its checks still run while the approval moves.
            github.lock().unwrap().known.insert(head, "pending");
            pass(&app, task).await;
            assert_eq!(
                base_updates::carries(task).await,
                [(head.to_owned(), "merge".to_owned())]
            );
            no_writes(&github);

            execute("UPDATE task_approval_carries SET hosted_ci = 'pending'").await;
            github.lock().unwrap().silent = true;
            pass(&app, task).await;
            no_writes(&github);
            if !draft {
                assert_eq!(admission_refusal(&s, task).await, CI);
            }

            // Only that kept it out.
            execute("UPDATE task_approval_carries SET hosted_ci = NULL").await;
            pass(&app, task).await;
            assert_eq!(merges(&github), [(61, head.to_owned())]);
            assert_eq!(github.lock().unwrap().ready_calls, usize::from(draft));
        })
        .await;
    }
}

/// The holds of a head do not depend on CI, so a head without any keeps each of them.
#[tokio::test]
async fn a_head_without_ci_keeps_its_dequeue_and_base_branch_holds() {
    const HELD: &str = "tasks.pr_merge.manually_dequeued";
    const MAIN_RED: &str = "tasks.pr_merge.main_red";
    for draft in [false, true] {
        for code in [HELD, MAIN_RED] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let s = state(&app).await;
                let task = without_ci(&s, &github).await;
                if draft {
                    reviewed_draft(&github, task).await;
                }
                if code == HELD {
                    db::sql(
                        "INSERT INTO task_pull_state (project_id, pull_request, dequeued_sha, dequeued_reason)
                         SELECT project_id, 61, ?1, 'MANUAL' FROM tasks",
                    )
                    .unwrap()
                    .bind(HEAD)
                    .statement()
                    .await
                    .unwrap();
                } else {
                    db::sql(
                        "UPDATE tasks SET admission_refusal = ?1, admission_refused_head = ?2, admission_refused_at = ?3,
                             base_checks = ?4",
                    )
                    .unwrap()
                    .bind(MAIN_RED)
                    .bind(HEAD)
                    .bind(db::ts(Utc::now()))
                    .bind(json!({"branch": "main", "checks": ["lint"]}).to_string())
                    .statement()
                    .await
                    .unwrap();
                    let red = vec![("lint", "completed", Some("failure"))];
                    github.lock().unwrap().commits.insert(BASE, red);
                }
                for _ in 0..2 {
                    pass(&app, task).await;
                    no_writes(&github);
                    assert_eq!(admission_refusal(&s, task).await, code, "draft: {draft}");
                }
                if !draft {
                    let queue = app.resolve::<dyn TaskMergeQueue>().await;
                    let op = run(&app, &*queue, task, 61).await;
                    assert_eq!(op.error_code.as_deref(), Some(code));
                    no_writes(&github);
                }
                // The end of the hold lets it go on, though CI never turns green.
                execute("UPDATE task_pull_state SET dequeued_sha = NULL, dequeued_reason = NULL").await;
                let green = vec![("lint", "completed", Some("success"))];
                github.lock().unwrap().commits.insert(BASE, green);
                pass(&app, task).await;
                assert_eq!(merges(&github), [(61, HEAD.to_owned())], "{code} draft: {draft}");
            })
            .await;
        }
    }
}

/// A documented repair of a repeated failure counts only with green CI. A head without any proves nothing about it.
#[tokio::test]
async fn a_documented_repair_without_green_ci_never_ends_the_hold_of_a_repeated_failure() {
    const REPEATED: &str = "tasks.pr_merge.ci_repeated_failure";
    for draft in [false, true] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            let task = without_ci(&s, &github).await;
            if draft {
                reviewed_draft(&github, task).await;
            }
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
            let summary = format!("ci-repeat-{}: waited for the port", &PENDING[..12]);
            db::sql(
                "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 VALUES (?1, ?1, ?1, 'repair', 'delivery', ?2, ?3, ?4)",
            )
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .bind(json!({"verification_summary": summary}).to_string())
            .bind(db::ts(Utc::now()))
            .statement()
            .await
            .unwrap();
            let held = async || {
                db::sql("SELECT state FROM task_ci_retries")
                    .unwrap()
                    .scalar::<String>()
                    .await
                    .unwrap()
                    .unwrap()
            };
            for _ in 0..2 {
                pass(&app, task).await;
                assert_eq!(admission_refusal(&s, task).await, REPEATED, "draft: {draft}");
                assert_eq!(held().await, "held");
                no_writes(&github);
            }
            if !draft {
                let queue = app.resolve::<dyn TaskMergeQueue>().await;
                let op = run(&app, &*queue, task, 61).await;
                assert_eq!(op.error_code.as_deref(), Some(REPEATED));
                assert_eq!(held().await, "held");
                no_writes(&github);
            }

            github.lock().unwrap().silent = false;
            pass(&app, task).await;
            assert_eq!(held().await, "cleared");
            assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        })
        .await;
    }
}

/// The CI read of a pass counts only for the head and base branch it was read for. A push or a retarget before the
/// admission reads the pull request again needs a read of its own, also in a dependency group.
#[tokio::test]
async fn a_changed_head_or_base_is_read_again_before_a_head_goes_without_ci() {
    fn push(github: &mut GitHub) {
        github.workflows.insert(MOVED.into(), vec!["ci.yml"]);
        github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
    }
    fn retarget(github: &mut GitHub) {
        github.required_checks = vec![json!({"context": "ci", "app_id": null})];
        github.pulls.get_mut(&61).unwrap()["base"]["ref"] = json!("release");
    }
    type Change = Option<fn(&mut GitHub)>;
    let changes: [(Change, String); 3] = [
        (Some(push), format!("git/trees/{MOVED}")),
        (Some(retarget), "rules/branches/release".to_owned()),
        (None, format!("git/trees/{HEAD}")),
    ];
    for dependency in [false, true] {
        for (change, read) in &changes {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let s = state(&app).await;
                let task = if dependency {
                    let tasks = group(&s, &github, None).await.map(|(task, _)| task);
                    register(&app, &tasks).await.unwrap();
                    let mut github = github.lock().unwrap();
                    github.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
                    github.no_merge_queue = true;
                    github.silent = true;
                    tasks[0]
                } else {
                    without_ci(&s, &github).await
                };
                // Reviewed as well, so nothing but its CI keeps the pushed head out first.
                approve(task, MOVED).await;
                github.lock().unwrap().after_tree = *change;
                requests(&github);
                let queue = app.resolve::<dyn TaskMergeQueue>().await;
                queue.task_published(task).await.unwrap();
                let kind = if dependency {
                    "tasks.dependency_merge"
                } else {
                    "tasks.pr_merge"
                };
                let started = operations(kind).await;
                let reads = requests(&github);
                let line = format!("GET /repos/acme/probe-project/{read}");
                assert!(reads.contains(&line), "{read}: {reads:#?}");
                if change.is_some() {
                    assert!(started.is_empty());
                    assert_eq!(admission_refusal(&s, task).await, CI, "{read}");
                    no_writes(&github);
                } else {
                    let op = settled(&app, started[0].id, task).await;
                    assert_eq!(op.status, db::Status::Succeeded);
                    assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
                }
            })
            .await;
        }
    }
}

#[tokio::test]
async fn a_pull_request_without_a_task_always_needs_green_ci() {
    for user in [owner(), app_bot()] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            auto_merge_project(&s).await;
            let mut pull = standalone(70, user);
            pull["mergeable"] = json!(true);
            {
                let mut github = github.lock().unwrap();
                github.pulls.insert(70, pull);
                github.no_merge_queue = true;
                github.silent = true;
                let approval = json!([{"user": owner(), "state": "APPROVED", "commit_id": HEAD}]);
                github.reviews.insert(70, approval);
            }
            tick().await;
            assert_eq!(
                handled(&s, "pull_request", &opened(70, HEAD)).await,
                "ignored"
            );
            no_writes(&github);
            github.lock().unwrap().silent = false;
            tick().await;
            assert_eq!(merges(&github), [(70, HEAD.to_owned())]);
        })
        .await;
    }
}
