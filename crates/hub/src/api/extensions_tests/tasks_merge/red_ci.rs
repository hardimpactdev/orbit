//! Actionable red CI (`task/publish-and-merge`): a red CI round's brief carries the redacted end of each failing job's
//! log, a merge group GitHub evicted a green head from starts the head's round from the group's checks, and red CI the
//! base branch shares waits for one shared repair task instead of a round per pull request.

use axum::http::Method;

use super::conflict::problem;
use super::reconcile::tick;
use super::webhook::{
    TRUSTED, accepted, admission_refusal, check_run, deliver_signed, feedback_group, operations,
    red_ci_node_order, red_ci_task, repairs,
};
use super::*;

const MAIN_RED: &str = "tasks.pr_merge.main_red";

/// [`red_ci_node_order`], refusing any other order, such as the provisioning of a shared repair task that starts by
/// itself.
fn repair_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        rpc::kind::TASK_RECEIPT | rpc::kind::TASK_TURN | rpc::kind::TASK_METRICS => {
            red_ci_node_order(kind, params)
        }
        _ => Err(ActionError::coded(
            "fixture.refused",
            "The fixture runs no other order.",
        )),
    }
}

/// The first conclusive CI result Tasks kept for `task`: its head, outcome and first red check.
async fn first_ci(task: i64) -> Option<(String, String, Option<String>)> {
    let row =
        db::sql("SELECT head_sha, outcome, first_check FROM task_first_ci WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .select_one()
            .await
            .unwrap()?;
    Some((
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
    ))
}

/// Waits until every red CI round sent so far has run.
async fn rounds_settled(app: &Application, tasks: &[i64]) {
    for op in operations("tasks.feedback_dispatch").await {
        let host = app.resolve::<dyn Host>().await;
        host.wait_operation(op.id, Duration::from_secs(5))
            .await
            .unwrap();
    }
    crate::extensions::settle_background().await;
    for &task in tasks {
        crate::api::tests::task_settled(app, task).await;
    }
}

/// The shared repairs as `(check_name, base_sha, task_id, finished)`, oldest first.
async fn shared_repairs() -> Vec<(String, String, i64, bool)> {
    db::sql(
        "SELECT check_name, base_sha, task_id, finished_at IS NOT NULL FROM task_main_repairs ORDER BY id",
    )
    .unwrap()
    .select()
    .await
    .unwrap()
    .iter()
    .map(|row| {
        (
            row.try_get(0).unwrap(),
            row.try_get(1).unwrap(),
            row.try_get(2).unwrap(),
            row.try_get(3).unwrap(),
        )
    })
    .collect()
}

async fn task_brief(s: &TestState, task: i64) -> Value {
    let (status, body) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

fn failure(name: &'static str) -> ActionsRun {
    (name, "completed", Some("failure"))
}

fn required_workflow(github: &MockGitHub) {
    let mut gh = github.lock().unwrap();
    gh.required_checks = vec![json!({"context": "Required checks", "app_id": 15368})];
    gh.actions = vec![
        failure("lint"),
        failure("Required checks"),
        failure("proofs-spike"),
    ];
    gh.workflow_runs.insert("proofs-spike", 8);
    gh.logs = BTreeMap::from([
        ("Required checks", Ok("aggregate output".into())),
        (
            "lint",
            Ok("GITHUB_TOKEN=ghs_syntheticprivatevalue\nmissing import".into()),
        ),
        ("proofs-spike", Ok("unrelated output".into())),
    ]);
}

#[tokio::test]
async fn red_ci_required_brief_includes_redacted_sibling_logs_and_excludes_other_workflows() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        required_workflow(&github);
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "scheduled").await;
        rounds_settled(&app, &[task]).await;

        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1);
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(brief.contains("Required checks (failure)") && brief.contains("lint (failure)"));
        assert!(brief.contains("#### Log tail: lint") && brief.contains("missing import"));
        assert!(brief.contains("[REDACTED]") && !brief.contains("syntheticprivatevalue"));
        assert!(!brief.contains("proofs-spike") && !brief.contains("unrelated output"));
        assert!(!brief.contains("aggregate output"));
    })
    .await;
}

#[tokio::test]
async fn red_ci_required_siblings_hold_for_infrastructure_then_a_shared_base_failure() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        required_workflow(&github);
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        for conclusion in ["cancelled", "timed_out"] {
            github.lock().unwrap().actions[0].2 = Some(conclusion);
            queue.task_published(task).await.unwrap();
            assert_eq!(admission_refusal(&s, task).await, CI_INFRA_FAILURE);
            assert!(repairs(&s, task).await.is_empty());
        }

        {
            let mut gh = github.lock().unwrap();
            gh.actions[0] = failure("lint");
            gh.commits.insert(BASE, vec![failure("lint")]);
        }
        queue.task_published(task).await.unwrap();
        crate::extensions::settle_background().await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        let shared = shared_repairs().await;
        assert_eq!(shared.len(), 1);
        assert_eq!((shared[0].0.as_str(), shared[0].1.as_str()), ("lint", BASE));
        assert!(repairs(&s, task).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_red_ci_brief_shows_bounded_redacted_log_tails_and_notes_a_log_github_does_not_give() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let mut log: String = (0..3000)
            .map(|line| format!("step {line} passed\n"))
            .collect();
        log.push_str(
            "export GITHUB_TOKEN=ghs_leakedtoken0123456789\nerror: lint failed on src/lib.rs\n",
        );
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("test"), failure("Required checks")];
            github.logs = BTreeMap::from([
                ("lint", Ok(log)),
                ("test", Err(410)),
                ("Required checks", Ok("summary of the other jobs\n".into())),
            ]);
        }
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "scheduled").await;
        rounds_settled(&app, &[task]).await;

        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 1);
        let brief = work[0]["brief"].as_str().unwrap();
        // Every failing check is listed with its details page; the summary job's log is never read for concrete jobs.
        assert!(
            brief.contains(
                "- lint (failure): https://github.com/acme/probe-project/actions/runs/7/job/9001"
            ),
            "{brief}"
        );
        assert!(brief.contains("- Required checks (failure)"), "{brief}");
        assert!(!brief.contains("summary of the other jobs"), "{brief}");
        // The log's end, redacted and bounded.
        assert!(
            brief.contains("#### Log tail: lint")
                && brief.contains("error: lint failed on src/lib.rs"),
            "{brief}"
        );
        assert!(
            !brief.contains("ghs_leakedtoken") && brief.contains("[REDACTED]"),
            "{brief}"
        );
        assert!(!brief.contains("step 0 passed"), "{brief}");
        assert!(brief.len() < 16_000, "{}", brief.len());
        // A log GitHub does not give is noted; the round still starts.
        assert!(
            brief.contains("#### Log tail: test\n(log unavailable:"),
            "{brief}"
        );
        assert_operations_hold_none_of(&[ACTIONS_TOKEN]).await;

        // The first red result on the head is the task's first CI result, and a later green one never replaces it.
        let (head, outcome, check) = first_ci(task).await.unwrap();
        assert_eq!((head.as_str(), outcome.as_str()), (HEAD, "failed"));
        assert!(check.is_some());
        github.lock().unwrap().actions = vec![("test", "completed", Some("success"))];
        tick().await;
        assert_eq!(first_ci(task).await.unwrap().1, "failed");
    })
    .await;
}

#[tokio::test]
async fn red_ci_the_base_branch_shares_waits_for_one_shared_repair_instead_of_a_round_per_pull_request()
 {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.commits.insert(BASE, vec![failure("lint")]);
            github.logs = BTreeMap::from([("lint", Ok("compiling\nGITHUB_TOKEN=ghs_syntheticprivatevalue\nerror: lint broke main\n".into()))]);
        }

        // Three pull requests red only on a check red on main: each waits, and one repair task opens.
        tick().await;
        tick().await;
        crate::extensions::settle_background().await;
        for &task in &tasks {
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }
        assert!(operations("tasks.feedback_dispatch").await.is_empty());
        let opened = shared_repairs().await;
        let [(check, sha, repair, false)] = opened.as_slice() else {
            panic!("one active repair: {opened:?}");
        };
        assert_eq!((check.as_str(), sha.as_str()), ("lint", BASE));
        assert_eq!(operations("tasks.main_repair").await.len(), 1);
        let shown = task_brief(&s, *repair).await;
        assert_eq!(shown["title"], "Repair lint on main");
            assert_eq!(shown["objectives"][0]["id"],"review");
            assert!(shown["objectives"][0]["verify_note"].is_string());
            assert_eq!(shown["brief_review"]["state"],"approved");
            assert_eq!(shown["brief_review"]["verdict"]["reviewer"],"system:create_ready");
            assert_eq!(shown["subtasks"],json!([]));
            assert!(shown["deliverables"].is_null());
        let brief = shown["brief"].as_str().unwrap();
        assert!(brief.contains(BASE) && brief.contains("error: lint broke main"), "{brief}");
        assert!(brief.contains("actions/runs/7/job/9000"), "{brief}");
        assert!(brief.contains("[REDACTED]") && !brief.contains("ghs_syntheticprivatevalue"));
        assert!(brief.contains("## Proof\n- Explain how the change addresses the failure"));

        // A shared repair task repairs its own red CI: its pull request is never held by a repair.
        db::sql(
            "INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, created_at)
             SELECT project_id, 'main', ?2, 'fmt', id, CURRENT_TIMESTAMP FROM tasks WHERE id = ?1",
        )
        .unwrap()
        .bind(tasks[0])
        .bind(BASE)
        .statement()
        .await
        .unwrap();
        tick().await;
        rounds_settled(&app, &tasks).await;
        assert_eq!(repairs(&s, tasks[0]).await.len(), 1);
        for &task in &tasks[1..] {
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }

        // A check red on the pull request alone needs its own round, whatever else main shares.
        github.lock().unwrap().actions = vec![failure("lint"), failure("test")];
        tick().await;
        rounds_settled(&app, &tasks).await;
        for &task in &tasks {
            let work = repairs(&s, task).await;
            assert_eq!(work.len(), 1, "{work:?}");
            assert_ne!(admission_refusal(&s, task).await, MAIN_RED);
        }
        let brief = repairs(&s, tasks[1]).await[0]["brief"].as_str().unwrap().to_owned();
        assert!(brief.contains("lint (failure)") && brief.contains("test (failure)"), "{brief}");
        assert_eq!(operations("tasks.main_repair").await.len(), 1);
        assert_eq!(shared_repairs().await.len(), 2);
        assert_operations_hold_none_of(&[ACTIONS_TOKEN, TOKEN]).await;
    })
    .await;
}

/// Cancels shared repair task `repair` and waits until its end, and the reconciliation it starts, settled.
async fn cancel_repair(app: &Application, s: &TestState, repair: i64) {
    let host = app.resolve::<dyn Host>().await;
    for op in operations("tasks.provision").await {
        host.wait_operation(op.id, Duration::from_secs(5))
            .await
            .unwrap();
    }
    crate::api::tests::task_settled(app, repair).await;
    let (status, body) = call(
        s,
        Method::POST,
        &format!("/api/v1/tasks/{repair}/cancel"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        host.wait_operation(id, Duration::from_secs(5))
            .await
            .unwrap()
            .status,
        orbit_extension::OperationStatus::Succeeded
    );
    crate::extensions::settle_background().await;
}

#[tokio::test]
async fn a_finished_repair_task_ends_its_repair_so_a_later_failure_opens_a_new_one() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.commits.insert(BASE, vec![failure("lint")]);
        }
        tick().await;
        crate::extensions::settle_background().await;
        let [(_, _, first, false)] = shared_repairs().await[..] else {
            panic!("one active repair");
        };

        // Cancelling the repair task ends the repair through Tasks' notification.
        cancel_repair(&app, &s, first).await;
        assert!(shared_repairs().await[0].3, "the repair ended");
        assert_eq!(operations("tasks.main_repair_finish").await.len(), 1);

        // Main is still red at the same commit: its one repair is spent, and the pull requests keep waiting.
        tick().await;
        crate::extensions::settle_background().await;
        assert_eq!(shared_repairs().await.len(), 1);
        assert_eq!(operations("tasks.main_repair").await.len(), 1);
        for &task in &tasks {
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }

        // Main moved and is still red: the next read opens a new repair task.
        {
            let mut github = github.lock().unwrap();
            github.tip = Some(GROUP);
            github.commits.insert(GROUP, vec![failure("lint")]);
        }
        tick().await;
        crate::extensions::settle_background().await;
        let opened = shared_repairs().await;
        let [_, (_, _, second, false)] = opened.as_slice() else {
            panic!("a second active repair: {opened:?}");
        };
        assert_ne!(*second, first);
        for &task in &tasks {
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }

        // A repair task that ended while the notification was missed ends at the runtime reconciliation.
        let host = app.resolve::<dyn Host>().await;
        for op in operations("tasks.provision").await {
            host.wait_operation(op.id, Duration::from_secs(5))
                .await
                .unwrap();
        }
        db::sql("UPDATE tasks SET status = 'cancelled', ended_at = updated_at WHERE id = ?1")
            .unwrap()
            .bind(*second)
            .statement()
            .await
            .unwrap();
        crate::extensions::reconcile_runtime("tasks").await;
        assert!(shared_repairs().await.iter().all(|repair| repair.3));
    })
    .await;
}

/// Once a shared repair ends, the pull requests that waited keep waiting while main's checks run, and then each gets one
/// round that merges main, without waiting for the next tick.
#[tokio::test]
async fn pull_requests_held_by_an_ended_repair_wait_for_main_to_settle_then_merge_it() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.commits.insert(BASE, vec![failure("lint")]);
        }
        tick().await;
        crate::extensions::settle_background().await;
        let [(_, _, repair, false)] = shared_repairs().await[..] else {
            panic!("one active repair");
        };

        // Main's checks still run after the repair: the pull requests keep waiting.
        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "in_progress", None)]);
        cancel_repair(&app, &s, repair).await;
        tick().await;
        crate::extensions::settle_background().await;
        for &task in &tasks {
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }

        // Main finished without running lint at all, as a path filter skips it: settled, so each is released.
        github.lock().unwrap().commits.insert(
            BASE,
            vec![
                ("Checks verdict", "completed", Some("success")),
                ("test", "completed", Some("success")),
            ],
        );
        tick().await;
        rounds_settled(&app, &tasks).await;
        for &task in &tasks {
            let work = repairs(&s, task).await;
            assert_eq!(work.len(), 1, "{work:?}");
            let brief = work[0]["brief"].as_str().unwrap();
            assert!(
                brief.contains("This pull request was held waiting for a shared repair of main."),
                "{brief}"
            );
            assert!(
                brief.contains(&format!("main is no longer red on lint at {BASE}")),
                "{brief}"
            );
            assert!(
                brief.contains("Fetch origin/main and merge it into the task branch"),
                "{brief}"
            );
            assert!(brief.contains("- lint (failure)"), "{brief}");
            assert_ne!(admission_refusal(&s, task).await, MAIN_RED);
        }
        assert_eq!(operations("tasks.main_repair").await.len(), 1);
    })
    .await;
}

/// An ended repair reads the waiting pull requests again at once: main green on the check releases them before any
/// tick.
#[tokio::test]
async fn an_ended_repair_releases_the_pull_requests_once_main_is_green_without_a_tick() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.commits.insert(BASE, vec![failure("lint")]);
        }
        tick().await;
        crate::extensions::settle_background().await;
        let [(_, _, repair, false)] = shared_repairs().await[..] else {
            panic!("one active repair");
        };

        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "completed", Some("success"))]);
        cancel_repair(&app, &s, repair).await;
        // The reconciliation the ended repair starts runs in the background, untracked: wait for its rounds.
        for _ in 0..400 {
            let mut started = 0;
            for &task in &tasks {
                started += usize::from(!repairs(&s, task).await.is_empty());
            }
            if started == tasks.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        rounds_settled(&app, &tasks).await;
        for &task in &tasks {
            let work = repairs(&s, task).await;
            assert_eq!(work.len(), 1, "{work:?}");
            assert!(
                work[0]["brief"]
                    .as_str()
                    .unwrap()
                    .contains("Fetch origin/main")
            );
            assert_ne!(admission_refusal(&s, task).await, MAIN_RED);
        }
        // Green on main marks the ended repair resolved, so it no longer counts toward the cap.
        let resolved: Option<String> = db::sql("SELECT resolved_base_sha FROM task_main_repairs")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .flatten();
        assert_eq!(resolved.as_deref(), Some(BASE));
    })
    .await;
}

/// A check that failed on the published head and was rerun green before the read no longer holds the head: no round
/// starts, the head joins the merge queue, and the failure stays recorded as audit evidence.
#[tokio::test]
async fn a_failure_rerun_green_admits_the_head_and_keeps_the_failure_as_evidence() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        // GitHub's read is green throughout: only the delivery shows the failure.
        let red = json!({"action": "completed", "check_run": {
            "head_sha": HEAD, "conclusion": "failure", "id": 9, "name": "lint",
            "details_url": "https://github.com/acme/probe-project/actions/runs/31/job/9",
            "pull_requests": [{"number": 61}]
        }});
        deliver_signed(&s, "check_run", &red).await;
        rounds_settled(&app, &[task]).await;
        assert!(repairs(&s, task).await.is_empty());
        assert!(operations("tasks.feedback_dispatch").await.is_empty());
        assert!(github.lock().unwrap().queued.contains(&61));
        assert_ne!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.failed_check"
        );

        // A repeated delivery or a tick starts nothing either, and the first failure stays recorded.
        deliver_signed(&s, "check_run", &red).await;
        tick().await;
        rounds_settled(&app, &[task]).await;
        assert!(repairs(&s, task).await.is_empty());
        assert_eq!(
            github.lock().unwrap().queued.iter().filter(|&&pr| pr == 61).count(),
            1
        );
        let row = db::sql(
            "SELECT failed_sha, failed_check, failed_at IS NOT NULL FROM task_pull_state WHERE pull_request = 61",
        )
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            (
                row.try_get::<String>(0).unwrap(),
                row.try_get::<String>(1).unwrap(),
                row.try_get::<i64>(2).unwrap()
            ),
            (HEAD.to_owned(), "lint".to_owned(), 1)
        );
    })
    .await;
}

/// [`repair_node_order`], for a round on any failing check.
fn any_round_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
        rpc::kind::TASK_TURN => {
            Ok(json!({"thread_id": "implementer", "run_id": params["request_id"]}))
        }
        _ => repair_node_order(kind, params),
    }
}

/// Waits for a round on each of `tasks` that a background reconciliation, untracked by the test, starts.
async fn rounds_started(s: &TestState, tasks: &[i64]) {
    for _ in 0..400 {
        let mut started = 0;
        for &task in tasks {
            started += usize::from(!repairs(s, task).await.is_empty());
        }
        if started == tasks.len() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Pull requests held by a repair of `lint`, which `feedback_group` published red on it as main is.
async fn held_group(s: &TestState, github: &MockGitHub) -> ([i64; 3], i64) {
    let tasks = feedback_group(s, github).await.map(|(task, _)| task);
    {
        let mut github = github.lock().unwrap();
        github.actions = vec![failure("lint")];
        github.commits.insert(BASE, vec![failure("lint")]);
    }
    tick().await;
    crate::extensions::settle_background().await;
    let [(_, _, repair, false)] = shared_repairs().await[..] else {
        panic!("one active repair");
    };
    for &task in &tasks {
        assert_eq!(admission_refusal(s, task).await, MAIN_RED);
    }
    (tasks, repair)
}

async fn assert_released(s: &TestState, tasks: &[i64]) {
    for &task in tasks {
        let work = repairs(s, task).await;
        assert_eq!(work.len(), 1, "{work:?}");
        let brief = work[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains("Fetch origin/main and merge it into the task branch"),
            "{brief}"
        );
        assert_ne!(admission_refusal(s, task).await, MAIN_RED);
    }
}

async fn resolved_base_sha() -> Option<String> {
    db::sql("SELECT resolved_base_sha FROM task_main_repairs")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .flatten()
}

/// A check main skipped is settled, not green: the held pull requests wait while its repair is active, are released
/// once it ended, and the repair still counts toward the cap.
#[tokio::test]
async fn a_check_main_skipped_releases_held_pull_requests_without_resetting_the_repair_cap() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (tasks, repair) = held_group(&s, &github).await;
        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "completed", Some("skipped"))]);
        tick().await;
        crate::extensions::settle_background().await;
        for &task in &tasks {
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }

        cancel_repair(&app, &s, repair).await;
        rounds_started(&s, &tasks).await;
        rounds_settled(&app, &tasks).await;
        assert_released(&s, &tasks).await;
        assert_eq!(resolved_base_sha().await, None);
    })
    .await;
}

/// A held pull request's own rerun still running, or a failed read of main, settles nothing: the refusal stays, no
/// ordinary round starts, and once main is green the release follows.
#[tokio::test]
async fn a_held_pull_request_keeps_waiting_through_a_pending_rerun_and_a_failed_read_of_main() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (tasks, repair) = held_group(&s, &github).await;
        let still_held = async || {
            tick().await;
            crate::extensions::settle_background().await;
            for &task in &tasks {
                assert!(repairs(&s, task).await.is_empty());
                assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
            }
        };
        // Its own rerun runs.
        github.lock().unwrap().actions = vec![("lint", "in_progress", None)];
        still_held().await;
        // Red again, and main cannot be read.
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.base_fails = true;
        }
        still_held().await;
        // Main readable again, its checks still running after the repair ended.
        {
            let mut github = github.lock().unwrap();
            github.base_fails = false;
            github
                .commits
                .insert(BASE, vec![("lint", "in_progress", None)]);
        }
        cancel_repair(&app, &s, repair).await;
        still_held().await;

        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "completed", Some("success"))]);
        tick().await;
        rounds_settled(&app, &tasks).await;
        assert_released(&s, &tasks).await;
    })
    .await;
}

/// A repair task that ended while the Gateway was down releases the held pull requests at start, without a tick.
#[tokio::test]
async fn a_repair_that_ended_while_the_gateway_was_down_releases_held_pull_requests_at_start() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (tasks, repair) = held_group(&s, &github).await;
        let host = app.resolve::<dyn Host>().await;
        for op in operations("tasks.provision").await {
            host.wait_operation(op.id, Duration::from_secs(5))
                .await
                .unwrap();
        }
        crate::api::tests::task_settled(&app, repair).await;
        db::sql("UPDATE tasks SET status = 'cancelled', ended_at = updated_at WHERE id = ?1")
            .unwrap()
            .bind(repair)
            .statement()
            .await
            .unwrap();
        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "completed", Some("success"))]);
        crate::extensions::reconcile_runtime("tasks").await;
        rounds_started(&s, &tasks).await;
        rounds_settled(&app, &tasks).await;
        assert_released(&s, &tasks).await;
        assert_eq!(resolved_base_sha().await.as_deref(), Some(BASE));
    })
    .await;
}

/// A red CI eviction of a green head waits for GitHub's destroyed merge group, in either delivery order, so its round
/// shows the group's failing checks; only a tick, with no group delivered, starts the eviction round.
#[tokio::test]
async fn a_red_ci_eviction_waits_for_its_destroyed_group_before_an_eviction_round() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        {
            let mut github = github.lock().unwrap();
            github.commits.insert(GROUP, vec![failure("lint")]);
            github.logs =
                BTreeMap::from([("lint", Ok("error: lint failed in the group\n".into()))]);
        }
        let dequeued = |number: u64| {
            json!({"action": "dequeued", "reason": "CI_FAILURE",
                "pull_request": {"number": number, "head": {"sha": HEAD}}})
        };
        let destroyed = |number: u64| {
            json!({"action": "destroyed", "reason": "dequeued", "merge_group": {
                "head_ref": format!("refs/heads/gh-readonly-queue/main/pr-{number}-0123"),
                "base_ref": "refs/heads/main", "head_sha": GROUP
            }})
        };
        let rounds = async |task: i64| {
            rounds_settled(&app, &[task]).await;
            repairs(&s, task).await
        };
        let group_round = |work: Vec<Value>| {
            assert_eq!(work.len(), 1, "{work:?}");
            let brief = work[0]["brief"].as_str().unwrap();
            assert!(
                brief.contains(&format!("CI failed on merge queue group {GROUP}")),
                "{brief}"
            );
            assert!(brief.contains("error: lint failed in the group"), "{brief}");
        };

        // Dequeued first: no round until the group is destroyed.
        deliver_signed(&s, "pull_request", &dequeued(61)).await;
        assert!(rounds(tasks[0]).await.is_empty());
        deliver_signed(&s, "merge_group", &destroyed(61)).await;
        group_round(rounds(tasks[0]).await);

        // Destroyed first: the dequeue finds the group.
        deliver_signed(&s, "merge_group", &destroyed(62)).await;
        assert!(rounds(tasks[1]).await.is_empty());
        deliver_signed(&s, "pull_request", &dequeued(62)).await;
        group_round(rounds(tasks[1]).await);

        // No group ever delivered: the tick starts the eviction round, and the head stays out of the queue.
        deliver_signed(&s, "pull_request", &dequeued(63)).await;
        assert!(rounds(tasks[2]).await.is_empty());
        assert_eq!(
            admission_refusal(&s, tasks[2]).await,
            "tasks.pr_merge.failed_check"
        );
        tick().await;
        let work = rounds(tasks[2]).await;
        assert_eq!(work.len(), 1, "{work:?}");
        let brief = work[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains(&format!(
                "GitHub removed published head {HEAD} from its merge queue (CI_FAILURE), and no failing merge-group \
                 check was available to inspect. Merge main and deliver a new commit:"
            )),
            "{brief}"
        );
        assert!(brief.contains("- merge_queue (CI_FAILURE)"), "{brief}");
        assert!(!brief.contains("rerun"), "{brief}");
        for &task in &tasks {
            assert_eq!(repairs(&s, task).await.len(), 1);
        }
        assert!(github.lock().unwrap().queued.is_empty());
    })
    .await;
}

/// GitHub may deliver the destroyed merge group before the pull request's dequeue: the head stays out of the queue until
/// the dequeue names its reason, which then decides alone. No queue request is sent in between.
#[tokio::test]
async fn a_destroyed_group_before_its_dequeue_holds_the_head_until_the_reason_arrives() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        {
            let mut github = github.lock().unwrap();
            github.commits.insert(GROUP, vec![failure("lint")]);
            github.logs =
                BTreeMap::from([("lint", Ok("error: lint failed in the group\n".into()))]);
        }
        let dequeued = |number: u64, reason: &str| {
            json!({"action": "dequeued", "reason": reason,
                "pull_request": {"number": number, "head": {"sha": HEAD}}})
        };
        let destroyed = |number: u64| {
            json!({"action": "destroyed", "reason": "dequeued", "merge_group": {
                "head_ref": format!("refs/heads/gh-readonly-queue/main/pr-{number}-0123"),
                "base_ref": "refs/heads/main", "head_sha": GROUP
            }})
        };
        let enqueues = |number: u64| {
            github
                .lock()
                .unwrap()
                .enqueues
                .iter()
                .filter(|&&pr| pr == number)
                .count()
        };

        for (number, &task) in (61..).zip(&tasks) {
            deliver_signed(&s, "merge_group", &destroyed(number)).await;
            rounds_settled(&app, &[task]).await;
            assert_eq!(enqueues(number), 0, "pr {number}");
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(
                admission_refusal(&s, task).await,
                "tasks.pr_merge.dequeue_pending"
            );
        }
        // A tick keeps waiting for the dequeue.
        tick().await;
        rounds_settled(&app, &tasks).await;
        assert!(github.lock().unwrap().enqueues.is_empty());

        // Red CI: the group's failing checks start the head's round, and the head stays out.
        deliver_signed(&s, "pull_request", &dequeued(61, "CI_FAILURE")).await;
        rounds_settled(&app, &[tasks[0]]).await;
        assert_eq!(enqueues(61), 0);
        let work = repairs(&s, tasks[0]).await;
        assert_eq!(work.len(), 1, "{work:?}");
        let brief = work[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains(&format!("CI failed on merge queue group {GROUP}")),
            "{brief}"
        );

        // By hand: held as a manual dequeue.
        deliver_signed(&s, "pull_request", &dequeued(62, "MANUAL")).await;
        rounds_settled(&app, &[tasks[1]]).await;
        assert_eq!(enqueues(62), 0);
        assert_eq!(
            admission_refusal(&s, tasks[1]).await,
            "tasks.pr_merge.manually_dequeued"
        );

        // A reason that holds nothing releases the green head into the queue once.
        deliver_signed(&s, "pull_request", &dequeued(63, "QUEUE_CLEARED")).await;
        rounds_settled(&app, &[tasks[2]]).await;
        assert_eq!(enqueues(63), 1);
        assert_eq!(enqueues(61) + enqueues(62), 0);
        assert!(repairs(&s, tasks[1]).await.is_empty());

        // A second queue cycle of the same head, again destroyed before its dequeue: the earlier `QUEUE_CLEARED` no
        // longer applies, so the head waits for this cycle's reason and is never queued in between.
        github.lock().unwrap().queued.retain(|&pr| pr != 63);
        deliver_signed(&s, "merge_group", &destroyed(63)).await;
        rounds_settled(&app, &[tasks[2]]).await;
        assert_eq!(enqueues(63), 1);
        assert_eq!(
            admission_refusal(&s, tasks[2]).await,
            "tasks.pr_merge.dequeue_pending"
        );
        tick().await;
        rounds_settled(&app, &tasks).await;
        assert_eq!(enqueues(63), 1);
        deliver_signed(&s, "pull_request", &dequeued(63, "CI_FAILURE")).await;
        rounds_settled(&app, &[tasks[2]]).await;
        assert_eq!(enqueues(63), 1);
        let work = repairs(&s, tasks[2]).await;
        assert_eq!(work.len(), 1, "{work:?}");
        assert!(
            work[0]["brief"]
                .as_str()
                .unwrap()
                .contains(&format!("CI failed on merge queue group {GROUP}")),
            "{work:?}"
        );
    })
    .await;
}

/// A timeout eviction whose destroyed group shows no failing check starts the eviction round once the group is read,
/// and the green head stays out of the queue until a new commit.
#[tokio::test]
async fn a_red_ci_eviction_with_no_failing_group_check_starts_an_eviction_round() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        github
            .lock()
            .unwrap()
            .commits
            .insert(GROUP, vec![("lint", "completed", Some("success"))]);
        let dequeued = json!({"action": "dequeued", "reason": "CI_TIMEOUT",
            "pull_request": {"number": 61, "head": {"sha": HEAD}}});
        let destroyed = json!({"action": "destroyed", "reason": "dequeued", "merge_group": {
            "head_ref": "refs/heads/gh-readonly-queue/main/pr-61-0123", "base_ref": "refs/heads/main",
            "head_sha": GROUP
        }});
        deliver_signed(&s, "pull_request", &dequeued).await;
        rounds_settled(&app, &[task]).await;
        assert!(repairs(&s, task).await.is_empty());
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.failed_check"
        );

        deliver_signed(&s, "merge_group", &destroyed).await;
        rounds_settled(&app, &[task]).await;
        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 1, "{work:?}");
        let brief = work[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains(&format!(
                "GitHub removed published head {HEAD} from its merge queue (CI_TIMEOUT)"
            )),
            "{brief}"
        );
        assert!(brief.contains("- merge_queue (CI_TIMEOUT)"), "{brief}");
        assert!(!brief.contains("rerun"), "{brief}");

        // The same head never starts a second round, and stays out of the queue.
        tick().await;
        rounds_settled(&app, &[task]).await;
        assert_eq!(repairs(&s, task).await.len(), 1);
        assert!(!github.lock().unwrap().queued.contains(&61));
    })
    .await;
}

#[tokio::test]
async fn a_merge_group_eviction_of_a_green_head_starts_one_round_from_the_group_checks() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        {
            let mut github = github.lock().unwrap();
            github.commits.insert(GROUP, vec![failure("lint"), ("test", "in_progress", None)]);
            github.logs = BTreeMap::from([("lint", Ok("error: lint failed in the group\n".into()))]);
            // A rerun on the head itself still runs.
            github.actions = vec![("rerun", "in_progress", None)];
        }
        let dequeued = json!({"action": "dequeued", "reason": "CI_FAILURE",
            "pull_request": {"number": 61, "head": {"sha": HEAD}}});
        let destroyed = json!({"action": "destroyed", "reason": "dequeued", "merge_group": {
            "head_ref": "refs/heads/gh-readonly-queue/main/pr-61-0123", "base_ref": "refs/heads/main",
            "head_sha": GROUP
        }});
        deliver_signed(&s, "pull_request", &dequeued).await;
        deliver_signed(&s, "merge_group", &destroyed).await;
        rounds_settled(&app, &[task]).await;
        // The head is not green yet: its own rerun may still fail, so the group's failure starts nothing, and the head
        // has no conclusive CI result.
        assert!(repairs(&s, task).await.is_empty());
        assert_eq!(first_ci(task).await, None);

        // Once the head settled green, the group's failure starts the head's round.
        github.lock().unwrap().actions.clear();
        tick().await;
        rounds_settled(&app, &[task]).await;
        assert_eq!(
            first_ci(task).await,
            Some((HEAD.to_owned(), "passed".to_owned(), None))
        );
        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 1);
        let brief = work[0]["brief"].as_str().unwrap();
        assert!(brief.contains(&format!("CI failed on merge queue group {GROUP} while the published head {HEAD} itself was green")), "{brief}");
        assert!(brief.contains("- lint (failure)") && brief.contains("- test (did not finish)"), "{brief}");
        assert!(brief.contains("error: lint failed in the group"), "{brief}");

        // The same head and group never start a second round.
        deliver_signed(&s, "merge_group", &destroyed).await;
        tick().await;
        rounds_settled(&app, &[task]).await;
        assert_eq!(repairs(&s, task).await.len(), 1);
        assert_eq!(operations("tasks.feedback_dispatch").await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn red_ci_on_a_head_the_task_did_not_publish_opens_no_shared_repair() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        // Each task published MOVED; GitHub shows its pull request at HEAD, red as main is.
        for (number, &task) in (61..).zip(&tasks) {
            publication(task, number, MOVED).await;
        }
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.commits.insert(BASE, vec![failure("lint")]);
        }
        tick().await;
        crate::extensions::settle_background().await;
        assert!(shared_repairs().await.is_empty());
        assert!(operations("tasks.main_repair").await.is_empty());
        for &task in &tasks {
            assert!(repairs(&s, task).await.is_empty());
            assert_ne!(admission_refusal(&s, task).await, MAIN_RED);
        }
    })
    .await;
}

#[tokio::test]
async fn red_ci_on_a_draft_is_no_first_ci_result_and_its_promotion_records_the_first() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
            github.actions = vec![failure("lint")];
        }
        // A red check a delivery names on a draft's head is not the task's first CI result.
        deliver_signed(&s, "check_run", &check_run(HEAD, "failure")).await;
        crate::extensions::settle_background().await;
        tick().await;
        assert_eq!(first_ci(task).await, None);

        // Ready for review and green, its first read records the first result.
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&61).unwrap()["draft"] = json!(false);
            github.actions.clear();
        }
        tick().await;
        assert_eq!(
            first_ci(task).await,
            Some((HEAD.to_owned(), "passed".to_owned(), None))
        );
    })
    .await;
}

/// The oldest red task pull request in the open snapshot of `task:insights`, by task.
async fn oldest_red(s: &TestState) -> Value {
    let (status, body) = call(s, Method::GET, "/api/v1/task-insights?period=24h", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["open"]["oldest_red_pr"]["task_id"].clone()
}

#[tokio::test]
async fn a_red_pull_request_closed_unmerged_leaves_the_open_snapshot_and_keeps_its_veto() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().actions = vec![failure("lint")];
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "scheduled").await;
        rounds_settled(&app, &[task]).await;
        assert_eq!(oldest_red(&s).await, json!(task));

        // Closed unmerged: no longer open work, but its red check stays recorded. Closing it also starts the task's
        // cancel, which waits for the task lock held here and then reads GitHub live: reopened by then, nothing ends.
        let host = app.resolve::<dyn Host>().await;
        let lock = host.try_lock("tasks", &task.to_string()).unwrap();
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["state"] = json!("closed");
        tick().await;
        // The group's other red pull requests are the open red work now.
        let oldest = oldest_red(&s).await;
        assert!(oldest.is_i64() && oldest != json!(task), "{oldest}");
        let row = db::sql("SELECT failed_sha, open FROM task_pull_state WHERE pull_request = 61")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                row.try_get::<String>(0).unwrap(),
                row.try_get::<i64>(1).unwrap()
            ),
            (HEAD.to_owned(), 0)
        );

        // Reopened on the same head, the veto still holds and the pull request is open red work again.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["state"] = json!("open");
        drop(lock);
        crate::extensions::settle_background().await;
        tick().await;
        assert_eq!(oldest_red(&s).await, json!(task));
        assert!(operations("tasks.cancel").await.is_empty());
    })
    .await;
}

const CI_INFRA_FAILURE: &str = "tasks.pr_merge.ci_infra_failure";

/// The CI of task-769's run 50795484505: one concrete job cancelled, and the summary jobs above it red because of it.
fn cancelled_contract_check() -> Vec<ActionsRun> {
    vec![
        (
            "Gateway API contract and decode-check",
            "completed",
            Some("cancelled"),
        ),
        ("lint", "completed", Some("success")),
        failure("Conn checks"),
        failure("Checks verdict"),
        failure("Required checks"),
    ]
}

/// Red CI that is only CI infrastructure, a cancelled or timed out job, starts no round: the task waits with
/// `ci_infra_failure` through a rerun that still runs, and the green rerun admits the head and clears the refusal.
#[tokio::test]
async fn a_cancelled_job_holds_admission_without_a_round_until_a_green_rerun_admits_the_head() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        let held = async || {
            tick().await;
            crate::extensions::settle_background().await;
            for &task in &tasks {
                assert!(repairs(&s, task).await.is_empty(), "task {task}");
                assert_eq!(admission_refusal(&s, task).await, CI_INFRA_FAILURE);
            }
            assert!(operations("tasks.feedback_dispatch").await.is_empty());
            assert!(github.lock().unwrap().enqueues.is_empty());
        };
        github.lock().unwrap().actions = cancelled_contract_check();
        held().await;
        // A timed out job instead is no code failure either, and a repeated read changes nothing.
        github.lock().unwrap().actions[0].2 = Some("timed_out");
        held().await;

        // The rerun runs: the refusal stays.
        github.lock().unwrap().actions = vec![
            ("Gateway API contract and decode-check", "in_progress", None),
            ("lint", "completed", Some("success")),
            ("Required checks", "queued", None),
        ];
        held().await;

        // The rerun is green: the head joins the merge queue and the refusal clears.
        github.lock().unwrap().actions = vec![
            (
                "Gateway API contract and decode-check",
                "completed",
                Some("success"),
            ),
            ("lint", "completed", Some("success")),
            ("Required checks", "completed", Some("success")),
        ];
        tick().await;
        rounds_settled(&app, &tasks).await;
        let queued = github.lock().unwrap().queued.clone();
        for (number, &task) in (61..).zip(&tasks) {
            assert!(queued.contains(&number), "pr {number}: {queued:?}");
            assert!(repairs(&s, task).await.is_empty(), "task {task}");
            assert_eq!(
                admission_refusal(&s, task).await,
                Value::Null,
                "task {task}"
            );
        }
        assert!(operations("tasks.feedback_dispatch").await.is_empty());
    })
    .await;
}

/// A rerun after CI infrastructure that fails for real starts the ordinary red CI round, which ends the wait.
#[tokio::test]
async fn a_real_failure_on_the_rerun_after_ci_infrastructure_starts_the_round_and_ends_the_wait() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        github.lock().unwrap().actions = cancelled_contract_check();
        tick().await;
        crate::extensions::settle_background().await;
        for &task in &tasks {
            assert_eq!(admission_refusal(&s, task).await, CI_INFRA_FAILURE);
        }

        // A fail-fast matrix: one job failed for real, so the cancelled one beside it is no infrastructure.
        github.lock().unwrap().actions = vec![
            failure("Gateway API contract and decode-check"),
            ("lint", "completed", Some("cancelled")),
            failure("Required checks"),
        ];
        tick().await;
        rounds_started(&s, &tasks).await;
        rounds_settled(&app, &tasks).await;
        for &task in &tasks {
            let work = repairs(&s, task).await;
            assert_eq!(work.len(), 1, "task {task}: {work:?}");
            assert_eq!(work[0]["current"], true);
            let brief = work[0]["brief"].as_str().unwrap();
            assert!(
                brief.contains("Gateway API contract and decode-check (failure)"),
                "{brief}"
            );
            assert_ne!(admission_refusal(&s, task).await, CI_INFRA_FAILURE);
        }
        assert!(github.lock().unwrap().enqueues.is_empty());
    })
    .await;
}

/// A rerun after CI infrastructure that settles with a real failure the task does not act on, here an interactive task
/// still being edited, replaces the wait with admission's own refusal instead of keeping `ci_infra_failure`.
#[tokio::test]
async fn a_real_failure_the_task_ignores_after_ci_infrastructure_ends_the_wait() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        github.lock().unwrap().actions = cancelled_contract_check();
        tick().await;
        crate::extensions::settle_background().await;
        for &task in &tasks {
            assert_eq!(admission_refusal(&s, task).await, CI_INFRA_FAILURE);
            db::sql("UPDATE tasks SET mode = 'interactive' WHERE id = ?1")
                .unwrap()
                .bind(task)
                .statement()
                .await
                .unwrap();
        }

        github.lock().unwrap().actions = vec![
            failure("Gateway API contract and decode-check"),
            failure("Required checks"),
        ];
        tick().await;
        crate::extensions::settle_background().await;
        for &task in &tasks {
            assert!(repairs(&s, task).await.is_empty(), "task {task}");
            assert_eq!(
                admission_refusal(&s, task).await,
                "tasks.pr_merge.ci_not_green"
            );
        }
        assert!(operations("tasks.feedback_dispatch").await.is_empty());
        assert!(github.lock().unwrap().enqueues.is_empty());
    })
    .await;
}

#[tokio::test]
async fn draft_waits_for_review_and_joins_concurrent_red_callbacks_once() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        managed_draft(task, HEAD, DraftReview::Pending).await;
        {
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
            gh.actions = vec![failure("lint")];
            gh.logs.insert(
                "lint",
                Ok("GITHUB_TOKEN=ghs_syntheticprivatevalue\ncheckout lint error".into()),
            );
        }
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        queue.task_published(task).await.unwrap();
        assert!(repairs(&s, task).await.is_empty());
        let verdict = json!({
            "commit":HEAD,
            "verdict":"changes_requested",
            "blocking_findings":[{"category":"regression","description":"Fix checkout validation"}]
        });
        db::sql(
            "UPDATE task_handoffs SET receipt=?3
            WHERE task_id=?1 AND commit_sha=?2",
        )
        .unwrap()
        .bind(task)
        .bind(HEAD)
        .bind(verdict.to_string())
        .statement()
        .await
        .unwrap();
        managed_draft(task, HEAD, DraftReview::Received).await;
        let (one, two) = tokio::join!(queue.task_published(task), queue.task_published(task));
        one.unwrap();
        two.unwrap();
        tick().await;
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1);
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(brief.contains("checkout lint error") && brief.contains("Fix checkout validation"));
        assert!(!brief.contains("syntheticprivatevalue"));
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 1);
        assert_eq!(github.lock().unwrap().ready_calls, 0);
    })
    .await;
}

#[tokio::test]
async fn draft_includes_other_checks_but_only_reads_logs_for_the_actions_app_id() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        managed_draft(task, HEAD, DraftReview::Received).await;
        {
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
            gh.actions = vec![failure("external"), failure("verify")];
            gh.check_apps
                .insert("external", json!({"id":999,"slug":"github-actions"}));
            gh.check_apps.insert("verify", json!({"id":15368}));
            gh.logs.insert("external", Ok("untrusted job".into()));
            gh.logs.insert("verify", Ok("actual job output".into()));
        }
        app.resolve::<dyn TaskMergeQueue>()
            .await
            .task_published(task)
            .await
            .unwrap();
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1);
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(brief.contains("external (failure)") && brief.contains("verify (failure)"));
        assert!(brief.contains("actual job output") && !brief.contains("untrusted job"));
        assert!(
            !requests(&github)
                .iter()
                .any(|r| r.ends_with(&format!("/jobs/{JOB}/logs")))
        );
    })
    .await;
}

#[tokio::test]
async fn hosted_draft_holds_jobless_startup_failure_and_shared_base_before_evidence() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        managed_draft(task, HEAD, DraftReview::Pending).await;
        db::sql(
            "UPDATE task_workflows
             SET state=json_set(state,'$.review.draft.needs_evidence',json('true'))
             WHERE task_id=?1",
        )
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        {
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
            gh.actions = vec![("verify", "completed", Some("startup_failure"))];
        }
        queue.task_published(task).await.unwrap();
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.ci_infra_failure"
        );
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("verify")];
            gh.commits.insert(BASE, vec![failure("verify")]);
            gh.logs.insert("verify", Ok("shared failure".into()));
        }
        queue.task_published(task).await.unwrap();
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert_eq!(shared_repairs().await.len(), 1);
        assert!(repairs(&s, task).await.is_empty());
        assert!(
            !requests(&github)
                .iter()
                .any(|r| r.contains("/actions/runs/"))
        );
        assert!(webhook::runs(&s, rpc::kind::TASK_TURN).is_empty());
    })
    .await;
}

#[tokio::test]
async fn green_draft_at_review_limit_parks_without_overwriting_admission() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), webhook::conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = webhook::conflict_task(&s, &github, None).await;
        managed_draft(task, HEAD, DraftReview::Received).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        for head in [PENDING, WRONG_CHECK] {
            db::sql(
                "INSERT INTO task_feedback_fixups (task_id,source,completed_at)
                 VALUES (?1,?2,?3)",
            )
            .unwrap()
            .bind(task)
            .bind(format!("checks:{head}"))
            .bind(db::ts(Utc::now()))
            .statement()
            .await
            .unwrap();
        }
        let verdict = json!({
            "commit":HEAD,
            "verdict":"changes_requested",
            "blocking_findings":[{"category":"regression","description":"Fix checkout validation"}]
        });
        db::sql(
            "UPDATE task_handoffs SET receipt=?3
             WHERE task_id=?1 AND commit_sha=?2 AND kind='review'",
        )
        .unwrap()
        .bind(task)
        .bind(HEAD)
        .bind(verdict.to_string())
        .statement()
        .await
        .unwrap();
        db::sql(
            "UPDATE tasks SET status='reviewing', admission_refusal='tasks.pr_merge.auto_merge_off'
             WHERE id=?1",
        )
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
        app.resolve::<dyn TaskMergeQueue>()
            .await
            .task_published(task)
            .await
            .unwrap();
        crate::extensions::settle_background().await;
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["attention"]["reason"], "review_limit");
        assert_eq!(
            shown["data"]["last_admission_refusal"],
            "tasks.pr_merge.auto_merge_off"
        );
        assert_eq!(operations("instance.sleep").await.len(), 1);
        assert_eq!(repairs(&s, task).await.len(), 2);
        assert_eq!(github.lock().unwrap().ready_calls, 0);
    })
    .await;
}

/// Red CI shared with main is no problem while its repair runs. Once the repair ended with main still red, the next
/// reconciliation says so on every waiting task, and main turning green clears it.
#[tokio::test]
async fn a_spent_repair_of_main_is_a_problem_until_main_recovers() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (tasks, repair) = held_group(&s, &github).await;
        let problems = async || {
            let mut shown = Vec::new();
            for task in tasks {
                let path = format!("/api/v1/tasks/{task}");
                shown.push(call(&s, Method::GET, &path, None).await.1["data"]["problem"].clone());
            }
            shown
        };
        assert_eq!(problems().await, vec![Value::Null; 3]);

        cancel_repair(&app, &s, repair).await;
        crate::extensions::settle_background().await;
        tick().await;
        let spent = problems().await;
        for problem in &spent {
            assert_eq!(problem["cause"], "Target branch is broken", "{problem}");
            assert!(
                problem["explanation"].as_str().unwrap().contains("by hand"),
                "{problem}"
            );
        }
        for &task in &tasks {
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }
        tick().await;
        assert_eq!(problems().await, spent);

        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "completed", Some("success"))]);
        tick().await;
        rounds_settled(&app, &tasks).await;
        assert_released(&s, &tasks).await;
        assert_eq!(problems().await, vec![Value::Null; 3]);
    })
    .await;
}

/// Moves everything the task's stuck clock reads `hours` back, the shared repairs' ends included.
async fn hours_ago(task: i64, hours: i64) {
    let then = db::ts(Utc::now() - chrono::TimeDelta::hours(hours));
    db::sql("UPDATE tasks SET updated_at = ?2, admission_refused_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(task)
        .bind(then)
        .statement()
        .await
        .unwrap();
    db::sql("UPDATE task_main_repairs SET finished_at = datetime('now', '-3 hours') WHERE finished_at IS NOT NULL")
        .unwrap()
        .statement()
        .await
        .unwrap();
}

/// A person pushes a fix to a pull request held by a spent repair: the first tick on the new head ends the problem while
/// its checks run, though the task published nothing and still waits as `main_red`.
#[tokio::test]
async fn a_push_to_a_held_pull_request_ends_its_problem() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (tasks, repair) = held_group(&s, &github).await;
        cancel_repair(&app, &s, repair).await;
        tick().await;
        let problem = async |task: i64| task_brief(&s, task).await["problem"].clone();
        for &task in &tasks {
            assert_eq!(problem(task).await["cause"], "Target branch is broken");
        }
        hours_ago(tasks[0], 2).await;
        let updated = task_brief(&s, tasks[0]).await["updated_at"].clone();
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
            github.actions = vec![("lint", "in_progress", None)];
        }
        for _ in 0..2 {
            tick().await;
            let shown = task_brief(&s, tasks[0]).await;
            assert_eq!(shown["problem"], Value::Null, "{shown}");
            assert_eq!(shown["last_admission_refusal"], MAIN_RED);
            assert_eq!(shown["updated_at"], updated);
        }
        // Nothing moved for an hour on the new head either.
        hours_ago(tasks[0], 2).await;
        assert_eq!(problem(tasks[0]).await["cause"], "Target branch is broken");
        // The others kept their head.
        assert_ne!(problem(tasks[1]).await, Value::Null);
    })
    .await;
}

/// A task whose own repair ended while main never settles stays a problem whatever other check is repaired meanwhile.
#[tokio::test]
async fn an_unrelated_repair_hides_no_stuck_task() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (tasks, repair) = held_group(&s, &github).await;
        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "in_progress", None)]);
        cancel_repair(&app, &s, repair).await;
        tick().await;
        let task = tasks[0];
        let problem = async || task_brief(&s, task).await["problem"].clone();
        assert_eq!(problem().await, Value::Null);
        hours_ago(task, 2).await;
        let stuck = problem().await;
        assert_eq!(stuck["cause"], "Target branch is broken", "{stuck}");
        db::sql(
            "INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, created_at)
             SELECT project_id, base_branch, base_sha, 'build', task_id, created_at FROM task_main_repairs",
        )
        .unwrap()
        .statement()
        .await
        .unwrap();
        assert_eq!(problem().await, stuck);
        db::sql("UPDATE task_main_repairs SET finished_at = CURRENT_TIMESTAMP WHERE check_name = 'build'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        assert_eq!(problem().await, stuck);
        // Its own check under repair again is Orbit at work.
        db::sql("UPDATE task_main_repairs SET finished_at = NULL WHERE check_name = 'lint'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        assert_eq!(problem().await, Value::Null);
    })
    .await;
}

/// A person's push passes the check main shares but fails another one. No agent takes a head the task did not publish, so
/// the shared repair of the old head's check is no work on it: 60 minutes later the task is a problem, while that repair
/// still runs and right after it ended.
#[tokio::test]
async fn a_push_that_fails_another_check_is_not_hidden_by_the_old_repair() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (tasks, repair) = held_group(&s, &github).await;
        let task = tasks[0];
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
            github.moved_green = true;
            github.actions = vec![("lint", "completed", Some("success")), failure("build")];
        }
        let quiet = async |minutes: i64| {
            let then = db::ts(Utc::now() - chrono::TimeDelta::minutes(minutes));
            db::sql("UPDATE tasks SET updated_at = ?2, admission_refused_at = ?2 WHERE id = ?1")
                .unwrap()
                .bind(task)
                .bind(then)
                .statement()
                .await
                .unwrap();
            let before = task_brief(&s, task).await["updated_at"].clone();
            tick().await;
            let shown = task_brief(&s, task).await;
            assert_eq!(shown["last_admission_refusal"], MAIN_RED);
            assert_eq!(shown["updated_at"], before);
            problem(&s, task).await
        };
        tick().await;
        assert_eq!(problem(&s, task).await, Value::Null);
        assert_eq!(quiet(59).await, Value::Null);
        // The repair of lint still runs.
        assert!(!shared_repairs().await[0].3);
        let stuck = quiet(60).await;
        assert_eq!(stuck["cause"], "Target branch is broken", "{stuck}");

        cancel_repair(&app, &s, repair).await;
        assert!(shared_repairs().await[0].3);
        assert_eq!(quiet(59).await, Value::Null);
        assert_eq!(quiet(60).await["cause"], stuck["cause"]);
        assert!(repairs(&s, task).await.is_empty());
    })
    .await;
}

/// An approved managed draft bounced into repair solely by a flaky CI check recovers automatically
/// once a rerun turns green on that same head — clearing `check_failed`, promoting out of draft,
/// and enqueuing the PR onto the merge queue.
#[tokio::test]
async fn green_ci_rerun_recovers_approved_draft_from_check_failed_and_enqueues() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "on"})).await.0,
            StatusCode::OK
        );
        managed_draft(task, HEAD, DraftReview::Received).await;
        {
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
            gh.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
            gh.actions = vec![failure("lint")];
            gh.logs.insert("lint", Ok("transient flake".into()));
        }
        // First reconcile observes red CI on the approved draft and starts a repair round.
        tick().await;
        assert_eq!(repairs(&s, task).await.len(), 1);
        assert_eq!(github.lock().unwrap().ready_calls, 0);

        // Simulate the implementer re-delivering HEAD unchanged and parking in `check_failed`
        // (`Step::Checking { commit: HEAD, operation: None }`), matching the live #1241 failure mode.
        db::sql(
            "UPDATE task_workflows
             SET state = json_set(
                 state,
                 '$.step',
                 json_object('Checking', json_object('handoff', 1, 'commit', ?2, 'operation', null))
             )
             WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(HEAD)
        .statement()
        .await
        .unwrap();
        db::sql(
            "UPDATE tasks
             SET status = 'running',
                 attention_reason = 'check_failed',
                 attention_message = 'Nothing changed since the review.',
                 attention_since = ?2,
                 admission_refusal = 'tasks.pr_merge.not_ready'
             WHERE id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();

        // A rerun turns CI green on the exact same HEAD.
        github.lock().unwrap().actions = vec![("lint", "completed", Some("success"))];
        tick().await;

        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["status"], "waiting_for_review", "{shown}");
        assert_eq!(shown["data"]["needs_attention"], json!(false), "{shown}");
        assert_eq!(github.lock().unwrap().ready_calls, 1);
        assert!(github.lock().unwrap().enqueues.contains(&61));
    })
    .await;
}
