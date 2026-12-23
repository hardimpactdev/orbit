//! The level-triggered pull request reconciler (`task/publish-and-merge`): signed deliveries and the periodic tick read
//! the live pull request, admit only trusted authors' pull requests without a task, keep a red head's veto and a manual
//! dequeue until a new head, and recover from dropped webhooks.

use orbit_gateway_test_support::github::{TEST_KEY, store_app_with_secret};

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

/// A Project on GitHub through the App, with Factory on, `auto_merge` on and `main` as its default branch.
pub(super) async fn auto_merge_project(s: &TestState) -> i64 {
    let project = create_project(s).await;
    record_serving().await;
    enable_factory(s).await;
    store_app_with_secret(TEST_KEY, Some(SECRET)).await;
    let (status, body) =
        patch_project(s, json!({"auto_merge": "on", "default_branch": "main"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    project
}

pub(super) async fn tick() {
    let tasks = crate::extensions::registry().find("tasks").unwrap();
    let [_, _, reconcile] = tasks.scheduled_work() else {
        panic!("Tasks schedules pull request reconciliation third");
    };
    crate::extensions::schedule::tick("tasks", reconcile)
        .await
        .unwrap();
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
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );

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

/// GitHub revokes the cached merge-queue token: Factory mints a new one once and keeps the red check its webhook named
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

/// `task:complete` with no merged webhook (`task/complete`): an open or closed-unmerged pull request is refused with
/// `tasks.not_merged`, `force` included, and GitHub that cannot be read refuses with `503`; nothing starts. Once GitHub
/// shows the pull request merged, `task:complete` records the merge and its commit before the teardown and ends the task
/// as `tasks.complete`, never archived; a repeat needs no GitHub. A late merged delivery, delivered twice, ends nothing
/// again.
#[tokio::test]
async fn task_complete_confirms_a_dropped_merge_webhook_live_and_refuses_an_unmerged_pull_request()
{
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
