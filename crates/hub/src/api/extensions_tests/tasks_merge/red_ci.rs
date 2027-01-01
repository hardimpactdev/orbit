//! Actionable red CI (`task/publish-and-merge`): a red CI round's brief carries the redacted end of each failing job's
//! log, a merge group GitHub evicted a green head from starts the head's round from the group's checks, and red CI the
//! base branch shares waits for one shared repair task instead of a round per pull request.

use axum::http::Method;

use super::actions::{
    Peer, failed, failed_all, failed_gpui, failed_short, failed_unittest, failed_verbose, scope,
};
use super::conflict::problem;
use super::reconcile::tick;
use super::webhook::{
    TRUSTED, accepted, admission_refusal, check_run, deliver_signed, feedback_group, operations,
    red_ci_node_order, red_ci_task, repairs,
};
use super::*;
use crate::api::metrics_node_tests::{self, MetricsNode};

const MAIN_RED: &str = "tasks.pr_merge.main_red";

/// [`red_ci_node_order`], refusing any other order, such as the provisioning of a shared repair task that starts by
/// itself.
fn repair_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        // A round for a check the base branch does not share names that check alone.
        rpc::kind::TASK_TURN
            if ["test (failure)", "fmt (failure)"]
                .iter()
                .any(|check| params["prompt"].as_str().unwrap().contains(check)) =>
        {
            Ok(json!({"thread_id": "implementer", "run_id": params["request_id"]}))
        }
        rpc::kind::TASK_RECEIPT
        | rpc::kind::TASK_TURN
        | rpc::kind::TASK_METRICS
        | rpc::kind::TASK_WORK
        | rpc::kind::TASK_HISTORY
        | action::INSTANCE_DESTROY => red_ci_node_order(kind, params),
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

/// A CI read can start a retry, a feedback round or admission for any pull request in the fixture.
async fn ci_settled() {
    super::reconcile::wait_operations(&[
        "tasks.ci_retry",
        "tasks.feedback_dispatch",
        "tasks.pr_merge",
    ])
    .await;
    crate::extensions::settle_background().await;
}

async fn rounds_settled(app: &Application, tasks: &[i64]) {
    ci_settled().await;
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
        assert!(!brief.contains("Required checks (failure)") && brief.contains("lint (failure)"));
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
async fn a_red_ci_brief_shows_bounded_redacted_log_tails_and_leaves_out_a_job_without_a_log() {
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
        // The related check is listed with its details page; the summary job's log is never read for concrete jobs.
        assert!(
            brief.contains(
                "- lint (failure): https://github.com/acme/probe-project/actions/runs/7/job/9001"
            ),
            "{brief}"
        );
        assert!(
            !brief.contains("Required checks") && !brief.contains("summary of the other jobs"),
            "{brief}"
        );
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
        // Without its log nobody knows whose the other failure is: the round starts without it.
        assert!(
            !brief.contains("- test (failure)") && !brief.contains("Log tail: test"),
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
        assert!(brief.contains("actions/runs/100/job/1000"), "{brief}");
        let kept: String = db::sql("SELECT signatures FROM task_main_repairs").unwrap().scalar().await.unwrap().unwrap();
        assert!(kept.contains("tests::lint"), "{kept}");
        assert!(brief.contains("[REDACTED]") && !brief.contains("ghs_syntheticprivatevalue"));
        assert!(brief.contains("## Proof\n- Explain how the change addresses the failure"));

        // A shared repair task repairs what it was opened for. Its pull request is never held by another repair.
        db::sql(
            "INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, signatures, created_at)
             SELECT project_id, 'main', ?2, 'fmt', id, ?3, CURRENT_TIMESTAMP FROM tasks WHERE id = ?1",
        )
        .unwrap()
        .bind(tasks[0])
        .bind(BASE)
        .bind(
            json!([{"workflow": 2, "job": "fmt", "platform": "linux", "suite": "probe", "identity": "tests::fmt"}])
                .to_string(),
        )
        .statement()
        .await
        .unwrap();
        tick().await;
        rounds_settled(&app, &tasks).await;
        // Another check that main shares is not its work and wakes nobody.
        assert!(repairs(&s, tasks[0]).await.is_empty());
        assert!(question(&s, tasks[0]).await.contains("tests::lint"));
        for &task in &tasks[1..] {
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }

        // Another test of its own check, which an earlier push of main failed too, is not its work either.
        let other = failed("conn-panel-device", "tests::other");
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("fmt")];
            github.ci.raw_logs = HashMap::from([("fmt", other.clone())]);
            github.ci.peers = vec![Peer::main("fmt", &other)];
        }
        read_once(&app, tasks[0]).await;
        assert!(repairs(&s, tasks[0]).await.is_empty());
        assert_eq!(requested(&github), 0);
        assert!(reruns().await.is_empty());
        assert!(question(&s, tasks[0]).await.contains("tests::other"));

        {
            let mut github = github.lock().unwrap();
            github.ci.raw_logs.clear();
            github.commits.insert(BASE, vec![failure("lint"), failure("fmt")]);
        }
        app.resolve::<dyn TaskMergeQueue>().await.task_published(tasks[0]).await.unwrap();
        rounds_settled(&app, &tasks).await;
        let work = repairs(&s, tasks[0]).await;
        assert_eq!(work.len(), 1);
        assert!(work[0]["brief"].as_str().unwrap().contains("fmt (failure)"));

        // A new related failure cannot release an existing base hold. Once lint passes,
        // only the related check goes into the repair brief.
        github.lock().unwrap().actions = vec![failure("lint"), failure("test")];
        tick().await;
        crate::extensions::settle_background().await;
        for &task in &tasks[1..] {
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        }
        github.lock().unwrap().commits.insert(BASE, vec![("lint", "completed", Some("success"))]);
        tick().await;
        rounds_settled(&app, &tasks).await;
        for &task in &tasks {
            let work = repairs(&s, task).await;
            assert_eq!(work.len(), 1, "{work:?}");
            assert_ne!(admission_refusal(&s, task).await, MAIN_RED);
        }
        let brief = repairs(&s, tasks[1]).await[0]["brief"].as_str().unwrap().to_owned();
        assert!(!brief.contains("lint (failure)") && brief.contains("test (failure)"), "{brief}");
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

/// A successful verdict on a path-filtered commit says nothing about the missing check.
#[tokio::test]
async fn a_missing_base_check_stays_held_until_it_runs_and_passes() {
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

        // Main finished without running lint at all, as a path filter skips it.
        github.lock().unwrap().commits.insert(
            BASE,
            vec![
                ("Checks verdict", "completed", Some("success")),
                ("test", "completed", Some("success")),
            ],
        );
        tick().await;
        crate::extensions::settle_background().await;
        for &task in &tasks {
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(problem(&s, task).await, Value::Null);
            hours_ago(task, 2).await;
            assert_eq!(problem(&s, task).await["cause"], "Target branch is broken");
        }
        assert_eq!(resolved_base_sha().await, None);
        assert!(reruns().await.is_empty());
        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "completed", Some("success"))]);
        tick().await;
        rounds_settled(&app, &tasks).await;
        // Main recovered, so each waiting task gets one merge-origin/main round.
        assert_released(&s, &tasks).await;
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
        // The reconciliation the ended repair starts runs in the background, untracked.
        released_soon(&app, &s, &tasks).await;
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

/// Each task that waited for main starts one merge-origin/main round once main recovers, clearing its
/// `main_red` hold without flagging human attention.
async fn assert_released(s: &TestState, tasks: &[i64]) {
    for &task in tasks {
        let rounds = repairs(s, task).await;
        assert_eq!(rounds.len(), 1, "task {task}: {rounds:?}");
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains("This pull request was held waiting for a shared repair of main.")
                && brief.contains("main is no longer red on lint")
                && brief.contains("Fetch origin/main and merge it into the task branch")
                && brief.contains("- lint (failure)"),
            "task {task}: {brief}"
        );
        assert_ne!(admission_refusal(s, task).await, MAIN_RED, "task {task}");
        assert!(question(s, task).await.is_empty(), "task {task}");
    }
}

/// Waits for the untracked background read that releases `tasks`, then checks it.
async fn released_soon(app: &Application, s: &TestState, tasks: &[i64]) {
    rounds_started(s, tasks).await;
    rounds_settled(app, tasks).await;
    assert_released(s, tasks).await;
}

async fn resolved_base_sha() -> Option<String> {
    db::sql("SELECT resolved_base_sha FROM task_main_repairs")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .flatten()
}

/// A skipped or neutral check proves no recovery, even when the repair task has ended.
#[tokio::test]
async fn skipped_and_neutral_checks_keep_the_hold_and_repair_cap() {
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
        for conclusion in ["skipped", "neutral"] {
            github
                .lock()
                .unwrap()
                .commits
                .insert(BASE, vec![("lint", "completed", Some(conclusion))]);
            tick().await;
            crate::extensions::settle_background().await;
            for &task in &tasks {
                assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
                assert!(repairs(&s, task).await.is_empty());
            }
            assert_eq!(resolved_base_sha().await, None);
            assert!(reruns().await.is_empty());
        }
        github
            .lock()
            .unwrap()
            .commits
            .insert(BASE, vec![("lint", "completed", Some("success"))]);
        tick().await;
        released_soon(&app, &s, &tasks).await;
        assert_eq!(resolved_base_sha().await.as_deref(), Some(BASE));
    })
    .await;
}

/// A later PR attempt can report a smaller set of failures. The hold still covers the original set.
#[tokio::test]
async fn every_original_check_must_pass_on_the_same_base_tip() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("lint"), failure("test")];
            gh.commits
                .insert(BASE, vec![failure("lint"), failure("test")]);
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert_eq!(shared_repairs().await.len(), 2);

        // The fixture also reports a successful commit status named "test" on every base tip.
        // That status cannot replace the original Actions job.
        let passed = |name| (name, "completed", Some("success"));
        github.lock().unwrap().actions = vec![failure("lint")];
        for checks in [
            vec![failure("lint"), passed("test")],
            vec![passed("lint"), failure("test")],
            vec![passed("lint"), passed("renamed test")],
            vec![passed("lint"), ("test", "completed", Some("neutral"))],
        ] {
            github.lock().unwrap().commits.insert(BASE, checks);
            read_once(&app, task).await;
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
            assert!(repairs(&s, task).await.is_empty());
            assert!(reruns().await.is_empty());
            assert!(question(&s, task).await.is_empty());
        }

        // Passing on the PR itself cannot stand in for the missing base result either.
        github.lock().unwrap().actions = vec![passed("lint"), passed("test")];
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert!(github.lock().unwrap().enqueues.is_empty());

        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("lint")];
            gh.commits
                .insert(BASE, vec![passed("lint"), passed("test")]);
        }
        read_once(&app, task).await;
        rounds_settled(&app, &[task]).await;
        assert_released(&s, &[task]).await;
        let rounds = repairs(&s, task).await;
        assert!(
            rounds[0]["brief"]
                .as_str()
                .unwrap()
                .contains("main is no longer red on lint, test at ")
        );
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

/// A repair task that ended while the Hub was down releases the held pull requests at start, without a tick.
#[tokio::test]
async fn a_repair_that_ended_while_the_hub_was_down_releases_held_pull_requests_at_start() {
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
        released_soon(&app, &s, &tasks).await;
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
        let group2 = "5555555555555555555555555555555555555555";
        {
            let mut gh = github.lock().unwrap();
            gh.queued.retain(|&pr| pr != 63);
            gh.commits.insert(group2, vec![failure("lint")]);
        }
        let destroyed_cycle2 = json!({"action": "destroyed", "reason": "dequeued", "merge_group": {
            "head_ref": "refs/heads/gh-readonly-queue/main/pr-63-0123",
            "base_ref": "refs/heads/main", "head_sha": group2
        }});
        deliver_signed(&s, "merge_group", &destroyed_cycle2).await;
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
                .contains(&format!("CI failed on merge queue group {group2}")),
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
        assert!(brief.contains("- lint (failure)"), "{brief}");
        assert!(!brief.contains("- test (did not finish)"), "{brief}");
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
    let (status, body) = metrics_node_tests::read(s, "/api/v1/task-insights?period=24h").await;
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
        let _metrics = MetricsNode::start(&app, &s).await;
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
            "Hub API contract and decode-check",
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
            ("Hub API contract and decode-check", "in_progress", None),
            ("lint", "completed", Some("success")),
            ("Required checks", "queued", None),
        ];
        held().await;

        // The rerun is green: the head joins the merge queue and the refusal clears.
        github.lock().unwrap().actions = vec![
            (
                "Hub API contract and decode-check",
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
            failure("Hub API contract and decode-check"),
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
                brief.contains("Hub API contract and decode-check (failure)"),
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
            // A task still in its edit loop takes no red CI round.
            db::sql("UPDATE task_workflows SET state = json_set(state, '$.interactive', json('{\"turns\": 1}')) WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .statement()
                .await
                .unwrap();
        }

        github.lock().unwrap().actions = vec![
            failure("Hub API contract and decode-check"),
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
async fn draft_repairs_only_actions_jobs_and_reads_no_other_apps_log() {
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
        assert!(!brief.contains("external (failure)") && brief.contains("verify (failure)"));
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
        let waits: bool = db::sql(
            "SELECT json_extract(state, '$.review.draft.needs_evidence') FROM task_workflows WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .scalar()
        .await
        .unwrap()
        .unwrap();
        assert!(waits, "a failure that is not the task's verifies nothing");
        assert_eq!(requested(&github), 0);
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
        // The held repair is recorded, but it was never sent, so it is not counted.
        assert_eq!(repairs(&s, task).await.len(), 3);
        let counted = db::sql(
            "SELECT count(*) FROM task_feedback_fixups WHERE task_id = ?1 AND ci_charge IN ('draft', 'ready')",
        )
        .unwrap()
        .bind(task)
        .scalar::<i64>()
        .await
        .unwrap();
        assert_eq!(counted, Some(2));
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
        rounds_settled(&app, &[task]).await;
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
        rounds_settled(&app, &[task]).await;

        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["status"], "waiting_for_review", "{shown}");
        assert_eq!(shown["data"]["needs_attention"], json!(false), "{shown}");
        assert_eq!(github.lock().unwrap().ready_calls, 1);
        assert!(github.lock().unwrap().enqueues.contains(&61));
    })
    .await;
}

/// A manual task paused for red CI gets a review comment, and then the rerun is green: the comment opens the next gate on
/// an awake task instance, and the head does not merge past it.
#[tokio::test]
async fn green_ci_rerun_of_a_manual_task_pauses_for_the_feedback_that_waited() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "on"})).await.0,
            StatusCode::OK
        );
        db::sql("UPDATE tasks SET mode = 'interactive' WHERE id = ?1")
            .unwrap()
            .bind(task)
            .statement()
            .await
            .unwrap();
        {
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
            gh.actions = vec![failure("lint")];
            gh.logs.insert("lint", Ok("transient flake".into()));
        }
        let gate = async || {
            let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            shown["data"].clone()
        };
        tick().await;
        rounds_settled(&app, &[task]).await;
        let shown = gate().await;
        assert_eq!(shown["manual_gate"], "post_publish_attention", "{shown}");
        db::sql(
            "INSERT INTO task_feedback_fixups (task_id, source, brief, ci_charge)
             VALUES (?1, 'review:5', 'Handle an empty cart.', 'none')",
        )
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();

        github.lock().unwrap().actions = vec![("lint", "completed", Some("success"))];
        tick().await;
        rounds_settled(&app, &[task]).await;
        let shown = gate().await;
        assert_eq!(shown["manual_gate"], "post_publish_attention", "{shown}");
        let detail = &shown["manual_gate_context"]["detail"];
        assert_eq!(detail, "Handle an empty cart.", "{shown}");
        let asleep = db::sql(
            "SELECT json_extract(state, '$.gate.wake') FROM task_workflows WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .scalar::<Option<bool>>()
        .await
        .unwrap()
        .flatten();
        assert_eq!(asleep, None, "the gate has its awake task instance");
        // The fixture's two other tasks are green too; this one stays out of the queue.
        let mut enqueues = super::merge_queue::enqueues(&github);
        enqueues.sort_unstable();
        assert_eq!(enqueues, [62, 63]);
    })
    .await;
}

/// Gives `task` a running conflict round whose published resolution `HEAD` passed its check.
async fn conflict_round(task: i64) {
    let round = json!({"head": PENDING, "base": BASE, "base_branch": "main"});
    for (statement, value) in [
        (
            "UPDATE task_workflows SET state = json_set(state, '$.merge_round', json(?2),
                 '$.conflict_merged', json('true')) WHERE task_id = ?1",
            round.to_string(),
        ),
        (
            "INSERT INTO task_conflict_rounds (task_id, pull_request, head, base, base_branch, operation_id,
                 source, request_id, prepared, created_at)
             SELECT ?1, 61, json_extract(?2, '$.head'), json_extract(?2, '$.base'), 'main',
                 '01890000-0000-7000-8000-000000000001', 'event', '01890000-0000-7000-8000-000000000002', 1,
                 '2026-12-20 10:00:00+00:00'",
            round.to_string(),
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
}

/// The checks stage of `task`'s current revision `HEAD`, as `task:show` answers it: its state and detail.
async fn shown_checks(s: &TestState, task: i64) -> (Value, Value) {
    let (_, shown) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    let revision = shown["data"]["delivery_revisions"]
        .as_array()
        .unwrap()
        .last()
        .unwrap();
    assert_eq!(revision["commit"], HEAD, "{revision}");
    let checks = &revision["stages"]["checks"];
    (checks["state"].clone(), checks["detail"].clone())
}

/// The approved resolution of a conflict round fails CI, and a rerun turns it green while the repair turn is at work.
/// The checks of its revision show that at once. When the turn ends without a new commit, the approval comes back, the
/// round is complete and the pull request joins the merge queue. The first failure stays recorded throughout.
#[tokio::test]
async fn green_ci_rerun_completes_an_approved_conflict_round_and_enqueues() {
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
        conflict_round(task).await;
        {
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
            gh.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
            gh.actions = vec![failure("lint")];
            gh.logs.insert("lint", Ok("transient flake".into()));
        }
        let failed = (json!("failed"), json!("lint"));
        let passed = (json!("passed"), Value::Null);
        let evidence = async || {
            let row = db::sql(
                "SELECT json_array(p.failed_sha, p.failed_check, p.failed_at, c.head_sha, c.outcome, c.first_check,
                     c.recorded_at)
                 FROM task_pull_state p JOIN task_first_ci c ON c.pull_request = p.pull_request
                 WHERE p.pull_request = 61",
            )
            .unwrap()
            .scalar::<String>()
            .await
            .unwrap();
            serde_json::from_str::<Value>(&row.unwrap()).unwrap()
        };
        let open_round = async || -> i64 {
            db::sql("SELECT count(*) FROM task_conflict_rounds WHERE task_id = ?1 AND completed_at IS NULL")
                .unwrap()
                .bind(task)
                .scalar()
                .await
                .unwrap()
                .unwrap()
        };
        tick().await;
        rounds_settled(&app, &[task]).await;
        assert_eq!(repairs(&s, task).await.len(), 1);
        // A tick that still reads red CI changes nothing.
        tick().await;
        assert_eq!(shown_checks(&s, task).await, failed);
        let first = evidence().await;
        assert_eq!(
            [&first[0], &first[1], &first[3], &first[4], &first[5]],
            [HEAD, "lint", HEAD, "failed", "lint"]
        );

        // Green while the repair turn is at work: shown, but the turn and its round go on.
        github.lock().unwrap().actions = vec![("lint", "completed", Some("success"))];
        tick().await;
        assert_eq!(shown_checks(&s, task).await, passed);
        assert_eq!(evidence().await, first);
        assert_eq!(open_round().await, 1);
        assert_eq!(github.lock().unwrap().ready_calls, 0);

        // CI fails again and no delivery names it: a tick alone shows that, whether the repair turn is at work or
        // delivered the same commit again and has nothing left to run. The recovery then reads red and does nothing.
        let step = async || {
            db::sql("SELECT json_extract(state, '$.step') FROM task_workflows WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .scalar::<String>()
                .await
                .unwrap()
                .unwrap()
        };
        let put = async |step: &str| {
            db::sql("UPDATE task_workflows SET state = json_set(state, '$.step', json(?2)) WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .bind(step.to_owned())
                .statement()
                .await
                .unwrap();
        };
        let at_work = step().await;
        let idle = json!({"Checking": {"handoff": 1, "commit": HEAD, "operation": null}}).to_string();
        // So it is while the base advanced into another conflict: the open round goes on, and CI still reports.
        for (case, step, mergeable) in [
            ("idle", &idle, true),
            ("at work", &at_work, true),
            ("at work in conflict", &at_work, false),
            ("idle in conflict", &idle, false),
        ] {
            let unchanged = async || {
                assert_eq!(evidence().await, first, "{case}");
                assert_eq!(open_round().await, 1, "{case}");
                assert_eq!(repairs(&s, task).await.len(), 1, "{case}");
                let github = github.lock().unwrap();
                assert_eq!(github.ready_calls, 0, "{case}");
                assert_eq!(github.pulls[&61]["draft"], true, "{case}");
                assert!(!github.enqueues.contains(&61), "{case}");
            };
            // An idle turn on a mergeable head would recover, so that case turns green while the turn is at work.
            put(if mergeable { &at_work } else { step }).await;
            {
                let mut github = github.lock().unwrap();
                github.pulls.get_mut(&61).unwrap()["mergeable"] = json!(mergeable);
                github.actions = vec![("lint", "completed", Some("success"))];
            }
            tick().await;
            assert_eq!(shown_checks(&s, task).await, passed, "{case}");
            unchanged().await;
            put(step).await;
            github.lock().unwrap().actions = vec![failure("lint")];
            for _ in 0..2 {
                tick().await;
                assert_eq!(shown_checks(&s, task).await, failed, "{case}");
            }
            unchanged().await;
        }

        // The next green read of the mergeable head still recovers the idle task.
        put(&idle).await;
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
            github.actions = vec![("lint", "completed", Some("success"))];
        }
        tick().await;
        rounds_settled(&app, &[task]).await;
        let (_, data) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(data["data"]["status"], "waiting_for_review", "{data}");
        assert_eq!(shown_checks(&s, task).await, passed);
        assert_eq!(open_round().await, 0);
        assert_eq!(evidence().await, first);
        assert_eq!(github.lock().unwrap().ready_calls, 1);
        assert!(github.lock().unwrap().enqueues.contains(&61));
    })
    .await;
}

/// A Ready pull request in a conflict round is never admitted, yet its checks follow each read of its head too.
#[tokio::test]
async fn a_ready_head_in_a_conflict_round_shows_its_current_checks() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().actions = vec![failure("lint")];
        github
            .lock()
            .unwrap()
            .logs
            .insert("lint", Ok("transient flake".into()));
        tick().await;
        conflict_round(task).await;
        let failed = (json!("failed"), json!("lint"));
        let passed = (json!("passed"), Value::Null);
        assert_eq!(shown_checks(&s, task).await, failed);
        for mergeable in [json!(true), json!(false), Value::Null] {
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = mergeable.clone();
            for (conclusion, expected) in [("success", &passed), ("failure", &failed)] {
                github.lock().unwrap().actions = vec![("lint", "completed", Some(conclusion))];
                tick().await;
                assert_eq!(&shown_checks(&s, task).await, expected, "{mergeable}");
            }
        }
        assert!(!github.lock().unwrap().queued.contains(&61));
    })
    .await;
}

/// Puts `task` back where its approved published head only waits for CI, as before its last red read.
async fn waiting_again(task: i64, github: &MockGitHub) {
    crate::extensions::settle_background().await;
    // Each independent scenario reuses the same synthetic run and job IDs.
    db::sql("DELETE FROM github_failure_history")
        .unwrap()
        .statement()
        .await
        .unwrap();
    for statement in [
        "DELETE FROM task_ci_retries WHERE task_id = ?1",
        "DELETE FROM task_feedback_fixups WHERE task_id = ?1",
        "DELETE FROM task_first_ci WHERE task_id = ?1",
        "UPDATE tasks SET status = 'waiting_for_review', attention_reason = NULL, attention_message = NULL,
             attention_since = NULL, admission_refusal = NULL WHERE id = ?1",
    ] {
        db::sql(statement).unwrap().bind(task).statement().await.unwrap();
    }
    db::sql("UPDATE task_workflows SET state = json(?2) WHERE task_id = ?1")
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
    github.lock().unwrap().ci = super::actions::Actions::default();
}

/// Reads the task's red CI once and waits for what it started.
async fn read_once(app: &Application, task: i64) {
    app.resolve::<dyn TaskMergeQueue>()
        .await
        .task_published(task)
        .await
        .unwrap();
    ci_settled().await;
}

/// The rerun rows as `(head, state)`, oldest first.
async fn reruns() -> Vec<(String, String)> {
    db::sql("SELECT head_sha, state FROM task_ci_retries ORDER BY claimed_at")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
        .collect()
}

fn requested(github: &MockGitHub) -> usize {
    github.lock().unwrap().ci.requested.len()
}

async fn question(s: &TestState, task: i64) -> String {
    let attention = task_brief(s, task).await["attention"].clone();
    if attention.is_null() {
        return String::new();
    }
    assert_eq!(attention["reason"], "check_failed", "{attention}");
    attention["message"].as_str().unwrap().to_owned()
}

fn set(github: &MockGitHub, change: impl FnOnce(&mut super::actions::Actions)) {
    change(&mut github.lock().unwrap().ci);
}

/// The runner stopped during checkout and the log confirms a GitHub outage.
fn checkout_outage(ci: &mut super::actions::Actions, conclusion: &str) {
    ci.raw_logs = HashMap::from([(
        "lint",
        "fatal: unable to access: The requested URL returned error: 503\n##[error]exit 128\n"
            .into(),
    )]);
    ci.steps = Some(json!([
        {"name": "Set up job", "conclusion": "success"},
        {"name": "Run actions/checkout@v7", "conclusion": conclusion},
        {"name": "Test", "conclusion": "skipped"},
    ]));
}

/// Whose a failure is follows from the whole diff's consumers and from recent independent work, and every missing,
/// expired or contradicting fact leaves it to a person.
#[tokio::test]
async fn attribution_uses_consumers_and_recent_peers() {
    const JOB_NAME: &str = "Rust tests (hub-1)";
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let hub = failed("orbit-hub", "api::nodes::list");
        let proto = || {
            scope(
                &["crates/proto/src/lib.rs"],
                &["orbit-proto"],
                &["orbit-proto", "orbit-hub"],
            )
        };
        let prose = || scope(&["docs/a.md"], &[], &[]);
        let files = |paths: &[&str]| {
            Some(
                paths
                    .iter()
                    .map(|path| json!({"filename": path}))
                    .collect::<Vec<_>>(),
            )
        };
        let consumer = || super::actions::Actions {
            files: files(&["crates/proto/src/lib.rs"]),
            scope: Some(proto()),
            raw_logs: HashMap::from([(JOB_NAME, hub.clone())]),
            ..Default::default()
        };
        let disjoint = || super::actions::Actions {
            files: files(&["docs/a.md"]),
            scope: Some(prose()),
            ..consumer()
        };
        let peers = |peers: Vec<Peer>| super::actions::Actions {
            peers,
            ..consumer()
        };
        let main = || Peer::main("Rust tests (hub-4)", &hub);
        let pull = || Peer::pull("Rust tests (hub-2)", &hub);
        let in_changed_file = format!(
            "thread 'api::nodes::list' (7) panicked at crates/proto/src/lib.rs:9:1:\n{hub}"
        );
        let mut renamed = disjoint();
        renamed.files = Some(vec![
            json!({"filename": "docs/a.md", "previous_filename": "crates/hub/src/a.rs"}),
        ]);
        let mut whole_rename = disjoint();
        whole_rename.files = Some(vec![
            json!({"filename": "docs/a.md", "previous_filename": "docs/b.md"}),
        ]);
        whole_rename.scope = Some(scope(&["docs/a.md", "docs/b.md"], &[], &[]));
        let planner = |peers| super::actions::Actions {
            files: files(&["tools/ci-plan/plan.py"]),
            scope: Some(scope(&["tools/ci-plan/plan.py"], &[], &[])),
            peers,
            ..consumer()
        };
        let unscoped = |peers| super::actions::Actions {
            scope: Some(Value::Null),
            peers,
            ..consumer()
        };
        let mut unknown_paths = disjoint();
        unknown_paths.scope.as_mut().unwrap()["complete"] = json!(false);
        let file = |peers| super::actions::Actions {
            raw_logs: HashMap::from([(JOB_NAME, in_changed_file.clone())]),
            peers,
            ..consumer()
        };
        // The failure it shows is on main too, but not every failure is shown.
        let short = || super::actions::Actions {
            raw_logs: HashMap::from([(JOB_NAME, failed_short("orbit-hub", "api::nodes::list"))]),
            ..peers(vec![main()])
        };
        // The excerpt starts after the failure's first line.
        let long = failed_verbose("orbit-hub", "api::nodes::list");
        let verbose = |peers| super::actions::Actions {
            raw_logs: HashMap::from([(JOB_NAME, long.clone())]),
            peers,
            ..consumer()
        };
        // The planner names the jobs of an edited workflow without a suite.
        let workflow = |path: &'static str, job: &str| {
            let mut edited = scope(&[path], &[], &[]);
            edited["suites"] = json!([{"job": job, "suite": "", "prefix": ""}]);
            super::actions::Actions {
                files: files(&[path]),
                scope: Some(edited),
                ..consumer()
            }
        };
        // One job runs both suites. The change is an input of `test_build` alone.
        let suite = |test: &str| {
            let mut actions = disjoint();
            let scope = actions.scope.as_mut().unwrap();
            scope["suites"] =
                json!([{"job": JOB_NAME, "suite": "unittest", "prefix": "test_build."}]);
            actions.raw_logs = HashMap::from([(JOB_NAME, failed_unittest(test))]);
            actions
        };
        for (case, actions, wanted) in [
            (
                "a consumer fails and nothing else does",
                consumer(),
                "repair",
            ),
            (
                "the base branch fails the same way",
                peers(vec![main()]),
                "ask",
            ),
            (
                "another test fails there",
                peers(vec![Peer::main(JOB_NAME, &failed("orbit-hub", "other"))]),
                "repair",
            ),
            (
                "that was too long ago",
                peers(vec![Peer {
                    hours_ago: 25,
                    ..main()
                }]),
                "repair",
            ),
            (
                "an unrelated pull request fails the same way",
                peers(vec![pull()]),
                "ask",
            ),
            (
                "that one can cause it too",
                peers(vec![Peer {
                    scope: Some(proto()),
                    path: "crates/proto/src/lib.rs",
                    ..pull()
                }]),
                "repair",
            ),
            (
                "its scope misses its change",
                peers(vec![Peer {
                    path: "crates/hub/src/a.rs",
                    ..pull()
                }]),
                "repair",
            ),
            (
                "it is from before scopes",
                peers(vec![Peer {
                    scope: None,
                    ..pull()
                }]),
                "repair",
            ),
            (
                "it is this pull request",
                peers(vec![Peer {
                    pull_request: Some(61),
                    ..pull()
                }]),
                "repair",
            ),
            (
                "a merge group holds unknown work",
                peers(vec![Peer {
                    event: "merge_group",
                    ..main()
                }]),
                "repair",
            ),
            (
                "a peer's log does not say what failed",
                peers(vec![Peer::main(JOB_NAME, "##[error]exit 1\n")]),
                "ask",
            ),
            (
                "a short log of main shows the same failure",
                peers(vec![Peer::main(
                    JOB_NAME,
                    &failed_short("orbit-hub", "api::nodes::list"),
                )]),
                "ask",
            ),
            ("the job's own log is short", short(), "ask"),
            (
                "only the list after the summary names the failure",
                verbose(vec![]),
                "repair",
            ),
            (
                "main's log is as long and names the same one",
                verbose(vec![Peer::main(JOB_NAME, &long)]),
                "ask",
            ),
            ("the failure is in a changed file", file(vec![]), "repair"),
            ("yet the base branch has it too", file(vec![main()]), "ask"),
            (
                "no other work was read in full",
                file(vec![Peer::main(JOB_NAME, "##[error]exit 1\n")]),
                "ask",
            ),
            (
                "an independent match could not be checked",
                super::actions::Actions {
                    peer_files_fail: true,
                    ..file(vec![pull()])
                },
                "ask",
            ),
            (
                "more matches than are checked",
                peers(vec![
                    Peer {
                        scope: Some(proto()),
                        path: "crates/proto/src/lib.rs",
                        ..pull()
                    };
                    6
                ]),
                "ask",
            ),
            ("no changed path reaches it", disjoint(), "ask"),
            (
                "the job runs a suite of other inputs",
                suite("monorepo.test_check.A.test_a"),
                "ask",
            ),
            (
                "the job runs the changed suite",
                suite("test_build.A.test_a"),
                "repair",
            ),
            (
                "it edits the workflow that tests a known package",
                workflow(".github/workflows/rust.yml", "Rust tests ("),
                "repair",
            ),
            (
                "it edits another workflow",
                workflow(
                    ".github/workflows/conn-server-checks.yml",
                    "Conn Server checks / ",
                ),
                "ask",
            ),
            ("a rename came from a reachable path", renamed, "ask"),
            ("both ends of a rename are prose", whole_rename, "ask"),
            ("the planner did not know a path", unknown_paths, "ask"),
            (
                "a changed planner vouches for itself",
                planner(vec![]),
                "ask",
            ),
            ("independent work does", planner(vec![main()]), "ask"),
            ("no scope and no peer", unscoped(vec![]), "ask"),
            (
                "no scope, but the base branch",
                unscoped(vec![main()]),
                "ask",
            ),
        ] {
            {
                let mut github = github.lock().unwrap();
                github.actions = vec![failure(JOB_NAME), failure("Required checks")];
                github.ci = actions;
            }
            read_once(&app, task).await;
            let asked = question(&s, task).await;
            let got = match (
                repairs(&s, task).await.len(),
                requested(&github),
                asked.is_empty(),
            ) {
                (1, 0, true) => "repair",
                (0, 0, false) => "ask",
                other => panic!("{case}: {other:?} {asked}"),
            };
            assert_eq!(got, wanted, "{case}: {asked}");
            assert!(reruns().await.is_empty(), "{case}");
            if wanted == "ask" {
                assert_eq!(
                    admission_refusal(&s, task).await,
                    "tasks.pr_merge.ci_not_green",
                    "{case}"
                );
                assert!(
                    asked.starts_with("Hosted CI needs a person"),
                    "{case}: {asked}"
                );
                assert!(asked.contains(JOB_NAME), "{case}: {asked}");
            }
            match case {
                "more matches than are checked" => {
                    assert!(asked.contains("5 inconclusive pull requests"), "{asked}")
                }
                "an independent match could not be checked" => {
                    assert!(asked.contains("GitHub API read failed"), "{asked}")
                }
                "a peer's log does not say what failed" => assert!(
                    asked.contains("a log did not identify every failure"),
                    "{asked}"
                ),
                _ => {}
            }
            waiting_again(task, &github).await;
        }
    })
    .await;
}

/// Only what the change can cause reaches the implementer, on a ready pull request, a draft and with early findings.
#[tokio::test]
async fn only_related_failures_reach_feedback() {
    const GPUI: &str = "Conn core and GPUI / GPUI desktop (macos-arm64)";
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let flaky = [
            ("conn-panel-device", "tests::hub_hosts::hub_host_reconnects_with_a_fresh_node_token"),
            ("orbit-agent", "macos::scaleset::tests::drains"),
        ];
        // The desktop job's own runner names the package only in its target's label.
        let gpui = failed_gpui(flaky[0].0, flaky[0].1, "crates/conn-panel-device/src/tests/hub_hosts.rs");
        let markdown = |ci: &mut super::actions::Actions| {
            ci.files = Some(vec![json!({"filename": "docs/guide.md"})]);
            ci.scope = Some(scope(&["docs/guide.md"], &[], &[]));
        };
        let red = |checks: Vec<ActionsRun>| github.lock().unwrap().actions = checks;

        // Prose cannot break either test. Leave the queue and show both failures without a retry.
        github.lock().unwrap().queued = vec![61];
        red(vec![failure(GPUI), failure("macOS agent"), failure("Required checks")]);
        set(&github, |ci| {
            markdown(ci);
            ci.raw_logs = HashMap::from([
                (GPUI, gpui.clone()),
                ("macOS agent", failed(flaky[1].0, flaky[1].1)),
            ]);
        });
        read_once(&app, task).await;
        assert!(repairs(&s, task).await.is_empty());
        let asked = question(&s, task).await;
        for (_, test) in flaky {
            assert!(asked.contains(test), "{asked}");
        }
        assert!(github.lock().unwrap().queued.is_empty());
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_not_green");
        assert_eq!(requested(&github), 0);
        assert!(reruns().await.is_empty());
        assert!(webhook::runs(&s, rpc::kind::TASK_TURN).is_empty());
        waiting_again(task, &github).await;

        // A single attempt with two verified checkout outages can rerun both failed jobs.
        red(vec![failure("lint"), failure("test"), failure("Required checks")]);
        set(&github, |ci| {
            checkout_outage(ci, "failure");
            ci.raw_logs.insert("test", ci.raw_logs["lint"].clone());
        });
        read_once(&app, task).await;
        assert_eq!(
            github.lock().unwrap().ci.requested,
            ["/repositories/1/actions/runs/7/rerun-failed-jobs"]
        );
        assert!(repairs(&s, task).await.is_empty() && question(&s, task).await.is_empty());
        waiting_again(task, &github).await;

        // A mixed run: one round for the related failures alone, and no rerun while it works.
        red(vec![failure(GPUI), failure("lint"), failure("mixed"), failure("Required checks")]);
        set(&github, |ci| {
            ci.raw_logs = HashMap::from([
                (GPUI, gpui.clone()),
                ("mixed", failed_all(&[("probe", "tests::own"), flaky[1]])),
            ]);
        });
        read_once(&app, task).await;
        read_once(&app, task).await;
        let rounds = repairs(&s, task).await;
        assert_eq!((rounds.len(), requested(&github)), (1, 0));
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(brief.contains("- lint (failure)") && brief.contains("probe tests::own"), "{brief}");
        assert!(brief.contains("#### Log tail: lint"), "{brief}");
        for unrelated in ["conn-panel-device", "hub_host_reconnects", "scaleset", "Required checks"] {
            assert!(!brief.contains(unrelated), "{unrelated}: {brief}");
        }
        waiting_again(task, &github).await;

        // A log that names fewer failures than it counts is no evidence of its own. The complete job beside it still is.
        red(vec![failure("cut"), failure("lint"), failure("Required checks")]);
        set(&github, |ci| ci.raw_logs = HashMap::from([("cut", failed_short("probe", "tests::shown"))]));
        read_once(&app, task).await;
        let rounds = repairs(&s, task).await;
        assert_eq!((rounds.len(), requested(&github)), (1, 0));
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(brief.contains("probe tests::lint") && !brief.contains("tests::shown"), "{brief}");
        waiting_again(task, &github).await;

        // An uncertain failure: a person gets the test, job, scope and history, and no secret.
        red(vec![failure(GPUI), failure("Required checks")]);
        let secret = format!("GITHUB_TOKEN=ghs_syntheticprivatevalue\n{}", failed("not-a-package", "tests::odd"));
        set(&github, |ci| ci.raw_logs = HashMap::from([(GPUI, secret)]));
        read_once(&app, task).await;
        let asked = question(&s, task).await;
        for part in [
            "not-a-package tests::odd",
            "https://github.com/acme/probe-project/actions/runs/7/job/9100 (attempt 1)",
            "https://github.com/acme/probe-project/pull/61",
            "the scope does not say",
            "no unrelated run of the last 24 hours",
            HEAD,
        ] {
            assert!(asked.contains(part), "{part}: {asked}");
        }
        assert!(!asked.contains("syntheticprivatevalue"));
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_not_green");
        // A repeated read asks the same question once. Evidence that arrives later answers it.
        let since = task_brief(&s, task).await["attention"].clone();
        read_once(&app, task).await;
        assert_eq!(task_brief(&s, task).await["attention"], since);
        assert_eq!((repairs(&s, task).await.len(), requested(&github)), (0, 0));
        // A person's start gives it to the task, with the evidence.
        let (status, body) = call(&s, Method::POST, &format!("/api/v1/tasks/{task}/start"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        settled(&app, id, task).await;
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        assert!(rounds[0]["brief"].as_str().unwrap().contains("not-a-package tests::odd"));
        assert!(question(&s, task).await.is_empty());
        waiting_again(task, &github).await;

        // A proven outage qualifies with either an ordinary failure or an infrastructure conclusion.
        for conclusion in ["failure", "timed_out"] {
            red(vec![("lint", "completed", Some(conclusion)), failure("Required checks")]);
            // The fixture only assigns a timed-out job an ID if it has a log.
            github.lock().unwrap().logs.insert("lint", Ok(String::new()));
            set(&github, |ci| checkout_outage(ci, conclusion));
            read_once(&app, task).await;
            assert_eq!((requested(&github), question(&s, task).await), (1, String::new()), "{conclusion}");
            assert_eq!(reruns().await, [(HEAD.to_owned(), "pending".to_owned())]);
            read_once(&app, task).await;
            assert_eq!(requested(&github), 1);
            assert!(question(&s, task).await.contains("one rerun"));
            assert_eq!(reruns().await, [(HEAD.to_owned(), "cleared".to_owned())]);
            assert!(repairs(&s, task).await.is_empty());
            github.lock().unwrap().logs.clear();
            waiting_again(task, &github).await;
        }

        // Findings return at once. The failure beside them comes along only when it is related and required.
        let findings = json!({"commit": HEAD, "verdict": "changes_requested",
            "blocking_findings": [{"category": "regression", "description": "Fix checkout validation"}]});
        db::sql("UPDATE task_handoffs SET receipt = ?3 WHERE task_id = ?1 AND commit_sha = ?2 AND kind = 'review'")
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .bind(findings.to_string())
            .statement()
            .await
            .unwrap();
        let review: i64 = db::sql("SELECT MAX(id) FROM task_handoffs WHERE task_id = ?1 AND commit_sha = ?2 AND kind = 'review'")
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        // A finished `lint` while the required summary is still missing or running: its workflow run, whether the summary
        // needs it, whether the summary already reports in run 7, and whether the change can cause the failure.
        for (case, run, needed, reported, related) in [
            ("related", 7, true, false, true),
            ("unrelated", 7, true, false, false),
            ("another run beside the required one", 8, true, true, true),
            ("an optional sibling", 7, false, true, true),
        ] {
            {
                let mut github = github.lock().unwrap();
                github.required_checks = vec![json!({"context": "Required checks", "app_id": 15368})];
                github.actions = vec![failure("lint")];
                github.workflow_runs = HashMap::from([("lint", run)]);
                if reported {
                    github.actions.push(("Required checks", "in_progress", None));
                    github.logs = BTreeMap::from([("Required checks", Ok(String::new()))]);
                }
                if !related {
                    github.ci.raw_logs = HashMap::from([("lint", failed(flaky[0].0, flaky[0].1))]);
                }
                if !needed {
                    github.ci.optional = vec!["lint"];
                }
            }
            rejected_draft(task, review, None).await;
            let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
            read_once(&app, task).await;
            let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
            assert_eq!(turns.len(), before + 1, "{case}");
            let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
            assert!(prompt.contains("Fix checkout validation"), "{prompt}");
            assert_eq!(prompt.contains("lint (failure)"), case == "related", "{case}: {prompt}");
            assert!(!prompt.contains("hub_host_reconnects"));
            assert_eq!((requested(&github), repairs(&s, task).await.len()), (0, 0));
            // The first required failure is kept whosever it is, so a later green head is no first pass.
            let first = first_ci(task).await.map(|(_, outcome, check)| (outcome, check));
            let required = matches!(case, "related" | "unrelated");
            assert_eq!(first, required.then(|| ("failed".into(), Some("lint".into()))), "{case}");
            waiting_again(task, &github).await;
        }

        // The planner's scope is gone, so nothing ties the job to the red summary. The summary itself is the first failure,
        // and no brief quotes it.
        {
            let mut github = github.lock().unwrap();
            github.required_checks = vec![json!({"context": "Required checks", "app_id": 15368})];
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.logs.clear();
            github.workflow_runs.clear();
            github.ci.scope = Some(Value::Null);
        }
        rejected_draft(task, review, None).await;
        read_once(&app, task).await;
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        assert!(prompt.contains("Fix checkout validation") && !prompt.contains("(failure)"), "{prompt}");
        let first = first_ci(task).await.unwrap();
        assert_eq!((first.1.as_str(), first.2.as_deref()), ("failed", Some("Required checks")));
        waiting_again(task, &github).await;

        // CI was recorded red before the verdict arrived. Whatever keeps its failure from the task now, the findings go
        // back by themselves.
        for unreadable in [true, false] {
            red(vec![failure("lint"), failure("Required checks")]);
            {
                let mut github = github.lock().unwrap();
                github.logs.clear();
                github.workflow_runs.clear();
                github.ci.unreadable = unreadable;
                github.ci.raw_logs = HashMap::from([("lint", failed(flaky[0].0, flaky[0].1))]);
            }
            rejected_draft(task, review, Some("Red")).await;
            let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
            read_once(&app, task).await;
            let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
            assert_eq!(turns.len(), before + 1, "{unreadable}");
            let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
            assert!(prompt.contains("Fix checkout validation") && !prompt.contains("lint (failure)"), "{prompt}");
            assert_eq!((requested(&github), question(&s, task).await), (0, String::new()));
            waiting_again(task, &github).await;
        }

        // A person's start on a rejected draft sends the findings with the CI failure.
        rejected_draft(task, review, Some("Red")).await;
        db::sql("UPDATE tasks SET status = 'reviewing', attention_reason = 'check_failed', attention_since = updated_at,
                 attention_message = 'Hosted CI needs a person: odd failure on ' || ?2 WHERE id = ?1")
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .statement()
            .await
            .unwrap();
        let (status, body) = call(&s, Method::POST, &format!("/api/v1/tasks/{task}/start"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        assert!(prompt.contains("odd failure") && prompt.contains("Fix checkout validation"), "{prompt}");
        assert_operations_hold_none_of(&[ACTIONS_TOKEN, RERUN_TOKEN, TOKEN]).await;
    })
    .await;
}

/// What the task's managed draft has recorded of its CI.
async fn draft_ci(task: i64) -> Option<String> {
    db::sql(
        "SELECT json_extract(state, '$.review.draft.ci') FROM task_workflows
         WHERE task_id = ?1 AND json_extract(state, '$.review.draft.ci') IS NOT NULL",
    )
    .unwrap()
    .bind(task)
    .scalar()
    .await
    .unwrap()
}

/// The reviewer of the managed draft hands in its verdict: an approval, or the rejecting handoff `rejection`.
async fn reviewed(task: i64, rejection: Option<i64>) {
    db::sql(
        "UPDATE task_workflows SET state = json_set(state, '$.review.draft.reviewed', json('true'),
             '$.review.draft.rejection', ?2) WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(rejection)
    .statement()
    .await
    .unwrap();
}

/// Records a sent CI repair of an earlier head that still counts as `charge`.
async fn count_repair(task: i64, head: &str, charge: &str) {
    db::sql(
        "INSERT OR REPLACE INTO task_feedback_fixups (task_id, source, completed_at, ci_charge)
         VALUES (?1, ?2, ?3, ?4)",
    )
    .unwrap()
    .bind(task)
    .bind(format!("checks:{head}"))
    .bind(db::ts(Utc::now()))
    .bind(charge)
    .statement()
    .await
    .unwrap();
}

/// How the CI repair of `head` counts.
async fn ci_charge(task: i64, head: &str) -> Option<String> {
    db::sql("SELECT ci_charge FROM task_feedback_fixups WHERE task_id = ?1 AND source = ?2")
        .unwrap()
        .bind(task)
        .bind(format!("checks:{head}"))
        .scalar()
        .await
        .unwrap()
}

/// Green CI on a rejected head ends the count of the CI repairs before it, though only the findings go back. Unfinished
/// CI, or a failure of the ready pull request, is not proven repaired.
#[tokio::test]
async fn green_ci_beside_findings_ends_the_count_of_the_draft_repairs() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        for recorded in [None, Some("Red")] {
            for (lint, draft) in [
                (("lint", "in_progress", None), "draft"),
                (("lint", "completed", Some("success")), "recovered"),
            ] {
                count_repair(task, PENDING, "draft").await;
                count_repair(task, WRONG_CHECK, "ready").await;
                let review = reject_head(task).await;
                rejected_draft(task, review, recorded).await;
                github.lock().unwrap().actions = vec![lint];
                let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
                queue.task_published(task).await.unwrap();
                crate::extensions::settle_background().await;
                let case = format!("{recorded:?}, {lint:?}");
                assert_eq!(
                    ci_charge(task, PENDING).await.as_deref(),
                    Some(draft),
                    "{case}"
                );
                assert_eq!(
                    ci_charge(task, WRONG_CHECK).await.as_deref(),
                    Some("ready"),
                    "{case}"
                );
                let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
                assert_eq!(turns.len(), before + 1, "{case}");
                let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
                assert!(
                    prompt.contains("Fix checkout validation"),
                    "{case}: {prompt}"
                );
            }
        }
    })
    .await;
}

/// A manual project without any check promotes its approved draft, which says nothing about earlier red CI. A check that
/// passed does.
#[tokio::test]
async fn a_promotion_without_checks_keeps_the_count_of_the_ci_repairs() {
    for (checked, charge) in [(false, "draft"), (true, "recovered")] {
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
        app.scope(async || {
            let s = state(&app).await;
            let task = red_ci_task(&s, &github).await;
            assert_eq!(
                patch_project(&s, json!({"auto_merge": "off"})).await.0,
                StatusCode::OK
            );
            count_repair(task, PENDING, "draft").await;
            managed_draft(task, HEAD, DraftReview::Received).await;
            {
                let mut github = github.lock().unwrap();
                github.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
                github.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
                github.actions = vec![("lint", "completed", Some("success"))];
                if !checked {
                    github.check_page = Some(json!({"total_count": 0, "check_runs": []}));
                    github.status_page =
                        Some(json!({"sha": HEAD, "total_count": 0, "statuses": []}));
                }
            }
            let queue = app.resolve::<dyn TaskMergeQueue>().await;
            queue.task_published(task).await.unwrap();
            crate::extensions::settle_background().await;
            assert_eq!(github.lock().unwrap().ready_calls, 1, "{charge}");
            assert_eq!(ci_charge(task, PENDING).await.as_deref(), Some(charge));
        })
        .await;
    }
}

/// The repair of a merge queue eviction counts until a newer attempt of the group's failed checks is green, also once the
/// repaired head is there. That says nothing about the evicted head, which stays out of the queue.
#[tokio::test]
async fn a_newer_green_attempt_of_the_evicted_group_ends_the_count_but_not_the_hold() {
    for moved in [false, true] {
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
        app.scope(async || {
            let s = state(&app).await;
            let task = feedback_group(&s, &github).await[0].0;
            // A job's ID follows its place among the logs, so an earlier name gives `lint` a newer attempt.
            let attempt = |lint: &'static str, earlier: &[&'static str]| {
                let mut github = github.lock().unwrap();
                github.commits.insert(
                    GROUP,
                    vec![("lint", "completed", Some(lint)), ("test", "completed", Some("success"))],
                );
                github.logs = earlier
                    .iter()
                    .chain(&["lint", "test"])
                    .map(|name| (*name, Ok("lint\n".to_owned())))
                    .collect();
            };
            attempt("failure", &[]);
            github.lock().unwrap().actions.clear();
            evict(&s, true).await;
            rounds_settled(&app, &[task]).await;
            crate::extensions::settle_background().await;
            assert_eq!(repairs(&s, task).await.len(), 1);
            assert_eq!(ci_charge(task, HEAD).await.as_deref(), Some("ready"));
            let hold = async || {
                db::sql("SELECT dequeued_reason FROM task_pull_state WHERE pull_request = 61 AND dequeued_sha = ?1")
                    .unwrap()
                    .bind(HEAD)
                    .scalar::<String>()
                    .await
                    .unwrap()
            };
            if moved {
                github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
            }
            for (lint, earlier, charge) in [
                // Still the failed attempt, whatever it shows now.
                ("success", [].as_slice(), "ready"),
                ("failure", ["a"].as_slice(), "ready"),
                ("success", ["a"].as_slice(), "recovered"),
            ] {
                attempt(lint, earlier);
                tick().await;
                crate::extensions::settle_background().await;
                let case = format!("{moved}: {lint}, {earlier:?}");
                assert_eq!(ci_charge(task, HEAD).await.as_deref(), Some(charge), "{case}");
                assert_eq!(hold().await.as_deref(), (!moved).then_some("CI_FAILURE"), "{case}");
                assert!(!github.lock().unwrap().queued.contains(&61), "{case}");
            }
            assert_eq!(repairs(&s, task).await.len(), 1);
        })
        .await;
    }
}

/// GitHub takes the green head of pull request 61 out of its merge queue, and names the merge group when it is `named`.
async fn evict(s: &TestState, named: bool) {
    let dequeued = json!({"action": "dequeued", "reason": "CI_FAILURE",
        "pull_request": {"number": 61, "head": {"sha": HEAD}}});
    deliver_signed(s, "pull_request", &dequeued).await;
    if named {
        let destroyed = json!({"action": "destroyed", "reason": "dequeued", "merge_group": {
            "head_ref": "refs/heads/gh-readonly-queue/main/pr-61-0123", "base_ref": "refs/heads/main",
            "head_sha": GROUP
        }});
        deliver_signed(s, "merge_group", &destroyed).await;
    }
}

/// The base branch requires only the summary of the merge group's checks. When it turns green, the failed job behind it
/// still needs a newer green attempt of its own.
#[tokio::test]
async fn a_green_summary_does_not_stand_in_for_the_failed_job_behind_it() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        // A job's ID follows its place among the logs, so an earlier name gives each a newer attempt.
        let attempt =
            |lint: Option<&'static str>, summary: &'static str, earlier: &[&'static str]| {
                let mut github = github.lock().unwrap();
                let mut group = vec![("Required checks", "completed", Some(summary))];
                group.extend(lint.map(|lint| ("lint", "completed", Some(lint))));
                github.commits.insert(GROUP, group);
                github.logs = earlier
                    .iter()
                    .chain(&["Required checks", "lint"])
                    .map(|name| (*name, Ok("lint\n".to_owned())))
                    .collect();
            };
        attempt(Some("failure"), "failure", &[]);
        {
            let mut github = github.lock().unwrap();
            github.required_checks = vec![json!({"context": "Required checks", "app_id": 15368})];
            github.actions = vec![("Required checks", "completed", Some("success"))];
        }
        evict(&s, true).await;
        rounds_settled(&app, &[task]).await;
        crate::extensions::settle_background().await;
        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 1);
        assert!(
            work[0]["brief"]
                .as_str()
                .unwrap()
                .contains("- lint (failure)")
        );
        assert_eq!(ci_charge(task, HEAD).await.as_deref(), Some("ready"));
        for (lint, workflow, charge) in [
            (Some("failure"), 7, "ready"),
            (None, 7, "ready"),
            // The job is gone, and a newer one of the same name belongs to another workflow's run.
            (Some("success"), 8, "ready"),
            (Some("success"), 7, "recovered"),
        ] {
            attempt(lint, "success", &["A"]);
            github
                .lock()
                .unwrap()
                .workflow_runs
                .insert("lint", workflow);
            tick().await;
            crate::extensions::settle_background().await;
            assert_eq!(
                ci_charge(task, HEAD).await.as_deref(),
                Some(charge),
                "{lint:?} of run {workflow}"
            );
        }
    })
    .await;
}

/// Reopening the pull request releases the evicted head, and its green checks restore the approval. They were green before
/// the eviction too, so its repair counts on, whether or not GitHub named a failed check. An ordinary failure of the head
/// is over.
#[tokio::test]
async fn a_reopened_green_head_does_not_end_the_count_of_its_eviction() {
    for (named, eviction, charge) in [
        (true, true, "ready"),
        (false, true, "ready"),
        (false, false, "recovered"),
    ] {
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
        app.scope(async || {
            let s = state(&app).await;
            let task = feedback_group(&s, &github).await[0].0;
            {
                let mut github = github.lock().unwrap();
                github.actions.clear();
                github.commits.insert(GROUP, vec![failure("lint")]);
                github.logs = BTreeMap::from([("lint", Ok("lint\n".into()))]);
            }
            evict(&s, named).await;
            // Without a merge group, the tick starts the round.
            tick().await;
            rounds_settled(&app, &[task]).await;
            crate::extensions::settle_background().await;
            let case = format!("named: {named}, eviction: {eviction}");
            assert_eq!(repairs(&s, task).await.len(), 1, "{case}");
            assert_eq!(ci_charge(task, HEAD).await.as_deref(), Some("ready"), "{case}");
            if !eviction {
                db::sql("UPDATE task_feedback_fixups SET ci_eviction = NULL WHERE task_id = ?1")
                    .unwrap()
                    .bind(task)
                    .statement()
                    .await
                    .unwrap();
            }
            // The implementer's turn ended without a delivery.
            db::sql(
                "UPDATE task_workflows SET state = json_set(state, '$.step.Agent.turn.Accepted.terminal', json('true'))
                 WHERE task_id = ?1",
            )
            .unwrap()
            .bind(task)
            .statement()
            .await
            .unwrap();
            let reopened = json!({"action": "reopened", "pull_request": {"number": 61, "head": {"sha": HEAD}}});
            deliver_signed(&s, "pull_request", &reopened).await;
            tick().await;
            crate::extensions::settle_background().await;
            let approved = db::sql("SELECT json_extract(state, '$.step.Approved') FROM task_workflows WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .scalar::<String>()
                .await
                .unwrap();
            assert_eq!(approved.as_deref(), Some(HEAD), "{case}: the green head recovered");
            assert_eq!(ci_charge(task, HEAD).await.as_deref(), Some(charge), "{case}");
        })
        .await;
    }
}

/// The task's `lint` failure beside a job that still runs.
fn lint_before_test(github: &MockGitHub) {
    github.lock().unwrap().actions = vec![failure("lint"), ("test", "in_progress", None)];
}

/// An approved draft repairs a failure that is proven to be its own while other checks still run, and once.
#[tokio::test]
async fn an_approved_draft_repairs_its_own_failure_before_ci_settles() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        managed_draft(task, HEAD, DraftReview::Received).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        lint_before_test(&github);
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let (one, two) = tokio::join!(queue.task_published(task), queue.task_published(task));
        one.unwrap();
        two.unwrap();
        read_once(&app, task).await;
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains("- lint (failure)") && brief.contains("probe tests::lint"),
            "{brief}"
        );
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 1);
        let first = first_ci(task)
            .await
            .map(|(_, outcome, check)| (outcome, check));
        assert_eq!(first, Some(("failed".into(), Some("lint".into()))));

        // The remaining checks of that head end red too, then green: the repair already works on it.
        for test in [failure("test"), ("test", "completed", Some("success"))] {
            github.lock().unwrap().actions = vec![failure("lint"), test];
            read_once(&app, task).await;
            tick().await;
        }
        assert_eq!(repairs(&s, task).await.len(), 1);
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), 1);
        assert_eq!(
            (requested(&github), question(&s, task).await),
            (0, String::new())
        );
        assert_eq!(github.lock().unwrap().ready_calls, 0);
    })
    .await;
}

/// Red CI that is proven while the reviewer works waits for the verdict and then joins it in one repair, before CI settles.
#[tokio::test]
async fn early_red_ci_joins_the_verdict_of_the_running_review_in_one_repair() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        for rejects in [false, true] {
            managed_draft(task, HEAD, DraftReview::Pending).await;
            lint_before_test(&github);
            let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
            read_once(&app, task).await;
            assert_eq!(draft_ci(task).await.as_deref(), Some("Red"));
            assert!(
                repairs(&s, task).await.is_empty(),
                "the reviewer keeps its turn"
            );
            assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), before);
            // A known red head is not read again until its verdict.
            requests(&github);
            read_once(&app, task).await;
            assert!(
                !requests(&github)
                    .iter()
                    .any(|request| request.ends_with("/logs"))
            );

            let rejection = if rejects {
                Some(reject_head(task).await)
            } else {
                None
            };
            reviewed(task, rejection).await;
            read_once(&app, task).await;
            for settled in [failure("test"), ("test", "completed", Some("success"))] {
                github.lock().unwrap().actions = vec![failure("lint"), settled];
                read_once(&app, task).await;
            }
            let rounds = repairs(&s, task).await;
            assert_eq!(rounds.len(), 1, "{rejects}: {rounds:?}");
            let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
            assert_eq!(turns.len(), before + 1, "{rejects}");
            let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
            assert!(prompt.contains("lint (failure)"), "{prompt}");
            assert_eq!(
                prompt.contains("Fix checkout validation"),
                rejects,
                "{prompt}"
            );
            waiting_again(task, &github).await;
        }

        // The failure recorded early is no longer proven when the change request comes: it goes back by itself, at once.
        let review = reject_head(task).await;
        rejected_draft(task, review, Some("Red")).await;
        lint_before_test(&github);
        set(&github, |ci| ci.unreadable = true);
        let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
        read_once(&app, task).await;
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns.len(), before + 1);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        assert!(
            prompt.contains("Fix checkout validation") && !prompt.contains("lint (failure)"),
            "{prompt}"
        );
    })
    .await;
}

/// Red CI recorded while the reviewer works says nothing about a change request once it is gone: the findings go back at
/// once, spend no CI repair and are not held for its limit.
#[tokio::test]
async fn findings_beside_recovered_or_unreadable_ci_go_back_by_themselves() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        for case in ["green rerun", "green rerun of hosted evidence", "failed read", "running again"] {
            // Both CI repairs of the task are spent.
            for head in [PENDING, WRONG_CHECK] {
                db::sql("INSERT INTO task_feedback_fixups (task_id, source, completed_at) VALUES (?1, ?2, ?3)")
                    .unwrap()
                    .bind(task)
                    .bind(format!("checks:{head}"))
                    .bind(db::ts(Utc::now()))
                    .statement()
                    .await
                    .unwrap();
            }
            managed_draft(task, HEAD, DraftReview::Pending).await;
            lint_before_test(&github);
            read_once(&app, task).await;
            assert_eq!(draft_ci(task).await.as_deref(), Some("Red"), "{case}");

            let rejection = reject_head(task).await;
            reviewed(task, Some(rejection)).await;
            if case == "green rerun of hosted evidence" {
                db::sql(
                    "UPDATE task_workflows SET state = json_set(state, '$.review.draft.needs_evidence', json('true'))
                     WHERE task_id = ?1",
                )
                .unwrap()
                .bind(task)
                .statement()
                .await
                .unwrap();
            }
            {
                let mut github = github.lock().unwrap();
                let test = if case == "running again" {
                    ("test", "in_progress", None)
                } else {
                    ("test", "completed", Some("success"))
                };
                github.actions = vec![("lint", "completed", Some("success")), test];
                github.check_page = (case == "failed read").then(|| json!({"total_count": "unreadable"}));
            }
            let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
            read_once(&app, task).await;
            read_once(&app, task).await;
            let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
            assert_eq!(turns.len(), before + 1, "{case}");
            let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
            assert!(prompt.contains("Fix checkout validation") && !prompt.contains("lint (failure)"), "{case}: {prompt}");
            assert_eq!(repairs(&s, task).await.len(), 2, "{case}: no CI repair is spent");
            assert_eq!(task_brief(&s, task).await["attention"], Value::Null, "{case}");
            github.lock().unwrap().check_page = None;
            waiting_again(task, &github).await;
        }
    })
    .await;
}

/// Installs a hold on the task as a concurrent refresh does: a question, a refusal, an open rerun or a repeated failure.
async fn install_hold(task: i64, hold: &str) {
    match hold {
        "question" => {
            db::sql(
                "UPDATE tasks SET attention_reason = 'check_failed', attention_since = updated_at,
                     attention_message = 'Hosted CI needs a person: odd failure on ' || ?2 WHERE id = ?1",
            )
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .statement()
            .await
            .unwrap();
        }
        "refusal" => {
            db::sql("UPDATE tasks SET admission_refusal = 'tasks.pr_merge.main_red' WHERE id = ?1")
                .unwrap()
                .bind(task)
                .statement()
                .await
                .unwrap();
        }
        _ => {
            claimed_before_restart(task).await;
            if hold == "repeated failure" {
                // Found on an earlier head: it holds the pull request whichever head is published.
                db::sql(
                    "UPDATE task_ci_retries SET state = 'held', head_sha = ?2 WHERE task_id = ?1",
                )
                .unwrap()
                .bind(task)
                .bind(PENDING)
                .statement()
                .await
                .unwrap();
            }
        }
    }
}

/// A refresh reads the finished failures without the task lock. A hold another refresh installs before it gets the lock
/// stands: nothing is recorded or sent for the failure, and only a change request goes back, by itself.
#[tokio::test]
async fn a_hold_installed_during_an_early_read_leaves_the_failure_to_settled_ci() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        let host = app.resolve::<dyn Host>().await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        for hold in ["question", "refusal", "open rerun", "repeated failure"] {
            for verdict in [
                "none",
                "approved",
                "rejected",
                "rejected after recorded red",
            ] {
                let rejects = verdict.starts_with("rejected");
                if rejects {
                    let review = reject_head(task).await;
                    let ci = (verdict != "rejected").then_some("Red");
                    rejected_draft(task, review, ci).await;
                } else if verdict == "none" {
                    managed_draft(task, HEAD, DraftReview::Pending).await;
                } else {
                    managed_draft(task, HEAD, DraftReview::Received).await;
                }
                let recorded = draft_ci(task).await;
                lint_before_test(&github);
                requests(&github);
                let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();

                // The refresh passed its first look at the holds once it reads the job's log, and then waits for the lock.
                let lock = host.lock("tasks", &task.to_string()).await.unwrap();
                let concurrent = async {
                    tokio::time::timeout(Duration::from_secs(20), async {
                        while !github
                            .lock()
                            .unwrap()
                            .requests
                            .iter()
                            .any(|request| request.ends_with("/logs"))
                        {
                            tokio::time::sleep(Duration::from_millis(2)).await;
                        }
                    })
                    .await
                    .expect("the refresh reads the failed job");
                    install_hold(task, hold).await;
                    drop(lock);
                };
                let (refreshed, ()) = tokio::join!(queue.task_published(task), concurrent);
                refreshed.unwrap();
                crate::extensions::settle_background().await;

                let case = format!("{hold}, {verdict}");
                assert!(repairs(&s, task).await.is_empty(), "{case}");
                let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
                assert_eq!(turns.len(), before + usize::from(rejects), "{case}");
                if rejects {
                    let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
                    assert!(
                        prompt.contains("Fix checkout validation"),
                        "{case}: {prompt}"
                    );
                    assert!(!prompt.contains("lint (failure)"), "{case}: {prompt}");
                } else {
                    assert_eq!(draft_ci(task).await, recorded, "{case}");
                    assert_eq!(first_ci(task).await, None, "{case}");
                }
                waiting_again(task, &github).await;
            }
        }
    })
    .await;
}

/// A question, an open rerun or a repeated failure makes each refresh read CI. A change request does not wait for that
/// read: it goes back alone when CI cannot be read. Its turn answers a question. The other holds stay for a later read.
#[tokio::test]
async fn a_held_draft_returns_its_findings_when_ci_cannot_be_read() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        for hold in ["question", "open rerun", "repeated failure"] {
            for recorded in [None, Some("Red")] {
                let case = format!("{hold}, {recorded:?}");
                let review = reject_head(task).await;
                rejected_draft(task, review, recorded).await;
                install_hold(task, hold).await;
                let held = reruns().await;
                lint_before_test(&github);
                github.lock().unwrap().check_page = Some(json!({"total_count": "unreadable"}));
                let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
                for _ in 0..2 {
                    // The refresh of a hold that stays still reports the failed read, so the delivery comes again.
                    let refreshed = queue.task_published(task).await;
                    assert_eq!(refreshed.is_err(), hold != "question", "{case}");
                    crate::extensions::settle_background().await;
                }
                let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
                assert_eq!(turns.len(), before + 1, "{case}");
                let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
                assert!(
                    prompt.contains("Fix checkout validation")
                        && !prompt.contains("lint (failure)"),
                    "{case}: {prompt}"
                );
                assert!(repairs(&s, task).await.is_empty(), "{case}");
                assert_eq!(
                    (question(&s, task).await, reruns().await),
                    (String::new(), held.clone()),
                    "{case}"
                );

                // Once CI can be read again, the refresh settles an open rerun as before.
                {
                    let mut github = github.lock().unwrap();
                    github.check_page = None;
                    github.actions = vec![("lint", "completed", Some("success"))];
                }
                read_once(&app, task).await;
                assert_eq!(
                    webhook::runs(&s, rpc::kind::TASK_TURN).len(),
                    before + 1,
                    "{case}"
                );
                let settled = if hold == "open rerun" {
                    vec![(HEAD.to_owned(), "cleared".to_owned())]
                } else {
                    held
                };
                assert_eq!(reruns().await, settled, "{case}");
                waiting_again(task, &github).await;
            }
        }
    })
    .await;
}

/// The recorded review of `HEAD` requests changes from now on. Returns its handoff.
async fn reject_head(task: i64) -> i64 {
    let findings = json!({"commit": HEAD, "verdict": "changes_requested",
        "blocking_findings": [{"category": "regression", "description": "Fix checkout validation"}]});
    db::sql(
        "UPDATE task_handoffs SET receipt = ?3 WHERE task_id = ?1 AND commit_sha = ?2 AND kind = 'review'
         RETURNING id",
    )
    .unwrap()
    .bind(task)
    .bind(HEAD)
    .bind(findings.to_string())
    .scalar()
    .await
    .unwrap()
    .unwrap()
}

/// Only a failure proven to be the task's starts anything before CI settles. The settled read still decides the others.
#[tokio::test]
async fn an_unproven_early_failure_waits_for_the_settled_read() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        for case in ["outage", "cancelled", "shared", "uncertain", "held", "unrelated"] {
            for review in [DraftReview::Pending, DraftReview::Received] {
                managed_draft(task, HEAD, review).await;
                lint_before_test(&github);
                {
                    let mut github = github.lock().unwrap();
                    github.commits.clear();
                    match case {
                        "outage" => {
                            github.ci.raw_logs = HashMap::from([(
                                "lint",
                                "fatal: unable to access: The requested URL returned error: 503\n##[error]exit 128\n".into(),
                            )]);
                            github.ci.steps = Some(json!([
                                {"name": "Run actions/checkout@v7", "conclusion": "failure"},
                                {"name": "Test", "conclusion": "skipped"},
                            ]));
                        }
                        "cancelled" => github.actions[0].2 = Some("cancelled"),
                        "shared" => _ = github.commits.insert(BASE, vec![failure("lint")]),
                        "uncertain" => {
                            github.ci.raw_logs = HashMap::from([("lint", failed("not-a-package", "tests::odd"))]);
                        }
                        "unrelated" => {
                            github.ci.files = Some(vec![json!({"filename": "docs/guide.md"})]);
                            github.ci.scope = Some(scope(&["docs/guide.md"], &[], &[]));
                            github.ci.raw_logs = HashMap::from([("lint", failed("orbit-agent", "tests::drains"))]);
                        }
                        _ => {}
                    }
                }
                if case == "held" {
                    // The task's own failure on a head that already waits for a rerun.
                    db::sql("UPDATE tasks SET admission_refusal = 'tasks.pr_merge.ci_retry' WHERE id = ?1")
                        .unwrap()
                        .bind(task)
                        .statement()
                        .await
                        .unwrap();
                }
                read_once(&app, task).await;
                assert_eq!(draft_ci(task).await, None, "{case}");
                assert!(repairs(&s, task).await.is_empty() && shared_repairs().await.is_empty(), "{case}");
                assert_eq!((requested(&github), question(&s, task).await), (0, String::new()), "{case}");
                assert!(webhook::runs(&s, rpc::kind::TASK_TURN).is_empty(), "{case}");
                if case != "unrelated" {
                    waiting_again(task, &github).await;
                }
            }
        }
        // After settlement the unrelated failure goes to a person.
        github.lock().unwrap().actions = vec![failure("lint"), ("test", "completed", Some("success"))];
        read_once(&app, task).await;
        assert_eq!((requested(&github), repairs(&s, task).await.len()), (0, 0));
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_not_green");
        assert!(question(&s, task).await.contains("tests::drains"));
        assert!(reruns().await.is_empty());
    })
    .await;
}

/// The checked commit of a conflict round waits as a draft while its round is open. A person's start gives its held
/// failure to that round's implementer once, with the round's commits and the open findings.
#[tokio::test]
async fn a_held_failure_of_a_checked_conflict_draft_is_assigned_in_its_round() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let findings = json!({"commit": HEAD, "verdict": "changes_requested",
            "blocking_findings": [{"category": "regression", "description": "Fix checkout validation"}]});
        db::sql("UPDATE task_handoffs SET receipt = ?3 WHERE task_id = ?1 AND commit_sha = ?2 AND kind = 'review'")
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .bind(findings.to_string())
            .statement()
            .await
            .unwrap();
        let review: i64 = db::sql("SELECT MAX(id) FROM task_handoffs WHERE task_id = ?1 AND commit_sha = ?2 AND kind = 'review'")
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        let implementer: i64 = db::sql(
            "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state,
                 environment_id, conversation_id, created_at)
             VALUES (?1, ?1, 'implementer', 'per_subtask', 'claudeAgent', 'claude-opus-5-5', 'medium', 'done',
                 'factory-task', 'implementer', ?2) RETURNING id",
        )
        .unwrap()
        .bind(task)
        .bind(db::ts(Utc::now()))
        .scalar()
        .await
        .unwrap()
        .unwrap();
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        rejected_draft(task, review, Some("Red")).await;
        let round = json!({"head": PENDING, "base": BASE, "base_branch": "main"});
        db::sql(
            "UPDATE task_workflows
             SET state = json_set(state, '$.merge_round', json(?2), '$.conflict_implementer', ?3) WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(round.to_string())
        .bind(implementer)
        .statement()
        .await
        .unwrap();
        db::sql("UPDATE tasks SET status = 'reviewing', attention_reason = 'check_failed', attention_since = updated_at,
                 attention_message = 'Hosted CI needs a person: tests::reconnects came back on ' || ?2 WHERE id = ?1")
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .statement()
            .await
            .unwrap();
        let before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
        // It was the last review of its loop, so a start needs guidance that corrects the approach.
        let rounds: Vec<_> = [9001, 9002, review]
            .map(|handoff| json!({"handoff": handoff, "commit": HEAD, "blockers": findings["blocking_findings"]}))
            .into();
        db::sql(
            "UPDATE task_workflows
             SET state = json_set(state, '$.keeps_history', json('true'), '$.review.history', json(?2)) WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(json!({"rounds": rounds}).to_string())
        .statement()
        .await
        .unwrap();
        let path = format!("/api/v1/tasks/{task}/start");
        let (status, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let refused = settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        assert_eq!(refused.error_code.as_deref(), Some("tasks.not_ready"));
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), before);
        assert!(question(&s, task).await.contains("tests::reconnects came back"));
        let guided = json!({"guidance": "Wait for the port instead"});
        let (status, body) = call(&s, Method::POST, &path, Some(guided)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        crate::extensions::settle_background().await;
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns.len(), before + 1);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        for part in ["tests::reconnects came back", "Fix checkout validation", "Wait for the port instead", PENDING, BASE] {
            assert!(prompt.contains(part), "{part}: {prompt}");
        }
        assert!(question(&s, task).await.is_empty());
        let saved: String = db::sql("SELECT json_object('round', json_extract(state, '$.merge_round'),
                 'implementer', json_extract(state, '$.conflict_implementer')) FROM task_workflows WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&saved).unwrap(),
            json!({"round": round, "implementer": implementer})
        );
    })
    .await;
}

/// The managed draft of `HEAD` with the rejecting review handoff `review`, and what its CI was last recorded as.
async fn rejected_draft(task: i64, review: i64, ci: Option<&str>) {
    managed_draft(task, HEAD, DraftReview::Received).await;
    db::sql(
        "UPDATE task_workflows
         SET state = json_set(state, '$.review.draft.rejection', ?2, '$.review.draft.ci', ?3) WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(review)
    .bind(ci)
    .statement()
    .await
    .unwrap();
}

/// The same job red on main proves nothing by its name, and only attributed jobs of required checks ever run again.
#[tokio::test]
async fn a_shared_job_name_neither_holds_wakes_nor_widens_the_rerun() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let flake = failed("conn-panel-device", "tests::reconnects");
        let odd = failed("not-a-package", "tests::odd");

        // Main's tip fails another test of the same job: no shared repair opens and the decision stands.
        for log in [&flake, &odd] {
            {
                let mut github = github.lock().unwrap();
                github.actions = vec![failure("lint"), failure("Required checks")];
                github.commits.insert(BASE, vec![failure("lint")]);
                github.ci.raw_logs = HashMap::from([("lint", log.clone())]);
            }
            read_once(&app, task).await;
            assert!(shared_repairs().await.is_empty() && repairs(&s, task).await.is_empty());
            assert_eq!(requested(&github), 0);
            assert!(reruns().await.is_empty());
            assert!(!question(&s, task).await.is_empty());
            assert_eq!(
                admission_refusal(&s, task).await,
                "tasks.pr_merge.ci_not_green"
            );
            waiting_again(task, &github).await;
        }
        // The tip's job failed this way only in its first attempt. The attempt main shows fails another test.
        {
            let mut github = github.lock().unwrap();
            github.ci.raw_logs = HashMap::from([("lint", flake.clone())]);
            github.ci.base_earlier = Some(flake.clone());
        }
        read_once(&app, task).await;
        assert!(shared_repairs().await.is_empty() && repairs(&s, task).await.is_empty());
        assert_eq!(requested(&github), 0);
        assert!(reruns().await.is_empty());
        assert!(question(&s, task).await.contains("tests::reconnects"));
        waiting_again(task, &github).await;
        github.lock().unwrap().commits.clear();

        // A job cut off after the checkout is nobody's proven failure: nothing runs again, not even the attributed one.
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![
                failure("lint"),
                ("slow", "completed", Some("timed_out")),
                failure("Required checks"),
            ];
            github.logs = BTreeMap::from([("slow", Ok("still testing".into()))]);
            github.ci.raw_logs = HashMap::from([("lint", flake.clone())]);
        }
        read_once(&app, task).await;
        assert_eq!(requested(&github), 0);
        assert!(question(&s, task).await.contains("the job was cut off"));
        waiting_again(task, &github).await;

        // An optional sibling, of a summary or of a directly required job, neither wakes the task nor runs again.
        for required in ["Required checks", "lint"] {
            {
                let mut github = github.lock().unwrap();
                github.logs.clear();
                github.required_checks = vec![json!({"context": required, "app_id": 15368})];
                github.actions = vec![failure("extra"), failure("lint")];
                if required != "lint" {
                    github.actions.push(failure(required));
                }
                github.ci.optional = vec!["extra"];
                checkout_outage(&mut github.ci, "failure");
            }
            read_once(&app, task).await;
            assert!(
                repairs(&s, task).await.is_empty() && question(&s, task).await.is_empty(),
                "{required}"
            );
            assert_eq!(
                github.lock().unwrap().ci.requested,
                ["/repositories/1/actions/jobs/9101/rerun"],
                "{required}"
            );
            waiting_again(task, &github).await;
        }

        // A claim from before a restart whose attempt still shows the outage: asked about, never sent again.
        {
            let mut github = github.lock().unwrap();
            github.required_checks.clear();
            github.actions = vec![("lint", "completed", Some("timed_out"))];
            github.logs = BTreeMap::from([(
                "lint",
                Ok("The requested URL returned error: 503\n##[error]timeout\n".into()),
            )]);
            github.ci.steps = Some(json!([
                {"name": "Set up job", "conclusion": "success"},
                {"name": "Run actions/checkout@v7", "conclusion": "timed_out"},
                {"name": "Test", "conclusion": "skipped"},
            ]));
        }
        claimed_before_restart(task).await;
        read_once(&app, task).await;
        read_once(&app, task).await;
        assert!(question(&s, task).await.contains("got no clear answer"));
        assert_eq!(requested(&github), 0);
        assert_eq!(reruns().await, [(HEAD.to_owned(), "claimed".to_owned())]);
    })
    .await;
}

/// The check must pass even if the latest attempt fails differently.
#[tokio::test]
async fn a_newer_attempt_that_fails_another_test_on_main_keeps_the_hold() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let shared = failed("conn-panel-device", "tests::reconnects");
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.commits.insert(BASE, vec![failure("lint")]);
            github.ci.raw_logs = HashMap::from([("lint", shared.clone())]);
            github.ci.base_log = Some(shared.clone());
            // An older run of main in the window, which the search never reaches once it has a match.
            github.ci.peers = vec![Peer {
                hours_ago: 9,
                ..Peer::main("docs", &failed("probe", "tests::docs"))
            }];
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert_eq!((shared_repairs().await.len(), requested(&github)), (1, 0));

        // Main's log cannot be read in full: whether its failure is still the same is open, so the wait stays.
        {
            let mut github = github.lock().unwrap();
            github.ci.base_earlier = Some(shared);
            github.ci.base_log = Some("##[error]Process completed with exit code 1.\n".into());
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert_eq!(requested(&github), 0);

        // A different failure still leaves lint red.
        github.lock().unwrap().ci.base_log = Some(failed("probe", "tests::another"));
        read_once(&app, task).await;
        assert_eq!(requested(&github), 0);
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert!(reruns().await.is_empty());
        assert!(repairs(&s, task).await.is_empty() && question(&s, task).await.is_empty());
        assert_eq!(shared_repairs().await.len(), 1);
    })
    .await;
}

/// A rerun of `HEAD` that was claimed when the Hub stopped.
async fn claimed_before_restart(task: i64) {
    db::sql(
        "INSERT INTO task_ci_retries (project_id, pull_request, head_sha, task_id, run_id, attempt, state,
             signatures, evidence, claimed_at, updated_at)
         SELECT project_id, 61, ?2, id, 7, 1, 'claimed', '[]', 'evidence', ?3, ?3 FROM tasks WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(HEAD)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// A red head leaves the merge queue before it is asked about or given to the task. When GitHub refuses, nothing changes.
#[tokio::test]
async fn a_queued_red_head_leaves_the_queue_before_it_is_held_or_repaired() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.ci.raw_logs = HashMap::from([("lint", failed("not-a-package", "tests::odd"))]);
            github.queued = vec![61];
            github.dequeue_fails = true;
        }
        read_once(&app, task).await;
        assert!(question(&s, task).await.is_empty());
        github.lock().unwrap().dequeue_fails = false;
        read_once(&app, task).await;
        assert!(github.lock().unwrap().queued.is_empty());
        assert!(!question(&s, task).await.is_empty());

        // Someone queued it again before a person starts the task, or pushed another commit.
        let start = async || {
            let path = format!("/api/v1/tasks/{task}/start");
            let (status, body) = call(&s, Method::POST, &path, None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            settled(
                &app,
                body["data"]["id"].as_str().unwrap().parse().unwrap(),
                task,
            )
            .await
        };
        {
            let mut github = github.lock().unwrap();
            github.queued = vec![61];
            github.dequeue_fails = true;
        }
        for (live, code) in [
            (HEAD, "tasks.pr_merge.github"),
            (MOVED, "tasks.pull_request_head_mismatch"),
        ] {
            github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(live);
            let refused = start().await;
            assert_eq!(refused.status, db::Status::Failed);
            assert_eq!(refused.error_code.as_deref(), Some(code));
            assert!(!question(&s, task).await.is_empty() && repairs(&s, task).await.is_empty());
            assert_eq!(github.lock().unwrap().queued, [61]);
        }
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(HEAD);
        github.lock().unwrap().dequeue_fails = false;
        assert_eq!(start().await.status, db::Status::Succeeded);
        assert!(github.lock().unwrap().queued.is_empty());
        assert_eq!(repairs(&s, task).await.len(), 1);
    })
    .await;
}

/// A held failure that comes back beside one the change caused is recorded before the repair starts, and the repair's
/// turn knows what its delivery must say.
#[tokio::test]
async fn a_repeat_beside_a_related_failure_is_recorded_before_the_repair() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        db::sql(
            "INSERT INTO task_ci_retries (project_id, pull_request, head_sha, task_id, run_id, attempt, state,
                 signatures, evidence, repeat_head_sha, repeat_handoff_id, claimed_at, updated_at)
             SELECT project_id, 61, ?2, id, 5, 1, 'held', ?3, 'evidence', ?2, 0, ?4, ?4 FROM tasks WHERE id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(PENDING)
        .bind(
            json!([{"workflow": 2, "job": "flaky", "platform": "linux", "suite": "conn-panel-device",
                    "identity": "tests::reconnects"}])
            .to_string(),
        )
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
        {
            // One job shows both failures.
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("flaky"), failure("lint"), failure("Required checks")];
            github.ci.raw_logs = HashMap::from([(
                "flaky",
                failed_all(&[("conn-panel-device", "tests::reconnects"), ("probe", "tests::own")]),
            )]);
        }
        read_once(&app, task).await;
        let rounds = repairs(&s, task).await;
        assert_eq!((rounds.len(), requested(&github)), (1, 0));
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(brief.contains("probe tests::own") && brief.contains("#### Log tail: lint"), "{brief}");
        assert!(!brief.contains("tests::reconnects") && !brief.contains("Log tail: flaky"), "{brief}");
        let row = db::sql("SELECT repeat_head_sha, repeat_handoff_id FROM task_ci_retries WHERE state = 'held'")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<String>(0).unwrap(), HEAD);
        assert!(row.try_get::<i64>(1).unwrap() > 0, "an earlier explanation no longer counts");
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        assert!(prompt.contains(&format!("ci-repeat-{}", &PENDING[..12])), "{prompt}");
    })
    .await;
}

/// One rerun per head whatever is delivered twice, lost, refused or restarted, and a failure that comes back holds the
/// pull request in every kind of admission until a newer head is green.
#[tokio::test]
async fn retry_once_across_restart_and_duplicate_webhooks() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        let task = tasks[0];
        // The other pull requests stay out of the way.
        for number in [62, 63] {
            github.lock().unwrap().pulls.get_mut(&number).unwrap()["draft"] = json!(true);
        }
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let flake = failed("conn-panel-device", "tests::reconnects");
        let outage = || {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
            checkout_outage(&mut github.ci, "failure");
        };
        let red = |log: &str| {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.ci.steps = None;
            github.ci.raw_logs = HashMap::from([("lint", log.to_owned())]);
        };
        let green = || {
            github.lock().unwrap().actions = vec![
                ("lint", "completed", Some("success")),
                ("Required checks", "completed", Some("success")),
            ];
        };
        let states = async || reruns().await.into_iter().map(|(_, state)| state).collect::<Vec<_>>();

        // Duplicate deliveries and the tick claim one rerun of the one failed job.
        outage();
        set(&github, |ci| ci.lags = true);
        let failed_check = check_run(HEAD, "failure");
        let (one, two, _) = tokio::join!(
            queue.task_published(task),
            queue.task_published(task),
            deliver_signed(&s, "check_run", &failed_check)
        );
        one.unwrap();
        two.unwrap();
        read_once(&app, task).await;
        assert_eq!(github.lock().unwrap().ci.requested, ["/repositories/1/actions/jobs/9100/rerun"]);
        assert_eq!((states().await, question(&s, task).await), (vec!["pending".to_owned()], String::new()));
        // GitHub runs it: the pull request waits, and green CI admits the same head.
        set(&github, |ci| ci.lags = false);
        github.lock().unwrap().actions = vec![("lint", "in_progress", None), ("Required checks", "queued", None)];
        read_once(&app, task).await;
        assert_eq!(states().await, ["pending"]);
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_retry");
        green();
        read_once(&app, task).await;
        assert_eq!(states().await, ["cleared"]);
        assert!(first_ci(task).await.is_some_and(|(_, outcome, _)| outcome == "failed"), "the first failure stays");
        assert_eq!(github.lock().unwrap().enqueues, [61]);
        github.lock().unwrap().queued.clear();
        // Another failure of the same head asks instead of running again.
        red(&failed("orbit-agent", "other"));
        read_once(&app, task).await;
        assert!(question(&s, task).await.contains("already used its one automatic rerun"));
        assert_eq!(requested(&github), 1);
        waiting_again(task, &github).await;

        // An answer that never came, a refused write and a claim from before a restart ask, and never send again.
        for (case, sent) in [("lost", 1), ("denied", 1), ("read only", 0), ("restart", 0)] {
            outage();
            set(&github, |ci| match case {
                "lost" => ci.rerun_status = Some(502),
                "denied" => ci.rerun_status = Some(403),
                "read only" => ci.read_only = true,
                _ => {}
            });
            if case == "restart" {
                claimed_before_restart(task).await;
            }
            // The write token is cached per process; a refused installation mints again.
            crate::github::read_cache::resolve().await.unwrap().clear();
            for _ in 0..3 {
                read_once(&app, task).await;
            }
            tick().await;
            crate::extensions::settle_background().await;
            assert_eq!((case, requested(&github), states().await), (case, sent, vec!["claimed".to_owned()]));
            assert!(!question(&s, task).await.is_empty(), "{case}");
            assert!(repairs(&s, task).await.is_empty(), "{case}");
            // The rerun did run after all, or a person ran it: green recovers as ever.
            green();
            read_once(&app, task).await;
            assert_eq!((states().await, question(&s, task).await), (vec!["cleared".to_owned()], String::new()), "{case}");
            github.lock().unwrap().queued.clear();
            waiting_again(task, &github).await;
        }

        // A rerun that never ends is bounded.
        outage();
        read_once(&app, task).await;
        github.lock().unwrap().actions = vec![("lint", "in_progress", None), ("Required checks", "queued", None)];
        read_once(&app, task).await;
        assert!(question(&s, task).await.is_empty());
        db::sql("UPDATE task_ci_retries SET updated_at = ?1").unwrap()
            .bind(db::ts(Utc::now() - TimeDelta::hours(4))).statement().await.unwrap();
        read_once(&app, task).await;
        assert!(question(&s, task).await.contains("has not finished"));
        waiting_again(task, &github).await;

        // Its required checks failed again, but a job they do not need still waits for a runner, so the run has no result.
        // That wait is bounded too: nothing is sent or held before the run ends.
        outage();
        read_once(&app, task).await;
        github.lock().unwrap().required_checks = vec![json!({"context": "Required checks", "app_id": 15368})];
        github.lock().unwrap().actions.push(("extra", "queued", None));
        set(&github, |ci| ci.optional = vec!["extra"]);
        read_once(&app, task).await;
        assert_eq!((states().await, question(&s, task).await), (vec!["pending".to_owned()], String::new()));
        for state in ["pending", "claimed"] {
            db::sql("UPDATE task_ci_retries SET state = ?1, updated_at = ?2").unwrap()
                .bind(state).bind(db::ts(Utc::now() - TimeDelta::hours(4))).statement().await.unwrap();
            read_once(&app, task).await;
            assert_eq!((states().await, requested(&github)), (vec!["pending".to_owned()], 1), "{state}");
            assert!(question(&s, task).await.contains("has not finished"), "{state}");
        }
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_retry");
        assert!(repairs(&s, task).await.is_empty());
        github.lock().unwrap().actions.pop();
        read_once(&app, task).await;
        assert_eq!((states().await, requested(&github)), (vec!["cleared".to_owned()], 1));
        assert!(question(&s, task).await.contains("one rerun"));
        github.lock().unwrap().required_checks.clear();
        waiting_again(task, &github).await;

        // The rerun fails with other errors: judged anew, but nothing runs a second time.
        outage();
        read_once(&app, task).await;
        red(&failed("orbit-agent", "other"));
        read_once(&app, task).await;
        assert_eq!((states().await, requested(&github)), (vec!["cleared".to_owned()], 1));
        assert!(question(&s, task).await.contains("orbit-agent other"));
        waiting_again(task, &github).await;

        // An existing claim from before the outage-only policy must still detect a repeat.
        claimed_before_restart(task).await;
        db::sql("UPDATE task_ci_retries SET state = 'pending', signatures = ?1, evidence = 'lint (attempt 1)' WHERE task_id = ?2")
            .unwrap()
            .bind(json!([
                {"workflow": 2, "job": "lint", "platform": "linux", "suite": "conn-panel-device", "identity": "tests::reconnects"},
                {"workflow": 2, "job": "lint", "platform": "linux", "suite": "orbit-agent", "identity": "once"}
            ]).to_string())
            .bind(task)
            .statement()
            .await
            .unwrap();
        set(&github, |ci| ci.reruns = 1);
        red(&flake);
        read_once(&app, task).await;
        assert_eq!((states().await, requested(&github)), (vec!["held".to_owned()], 0));
        let asked = question(&s, task).await;
        for part in ["came back after its one rerun", "tests::reconnects", "(attempt 1)", "(attempt 2)", HEAD, "/pull/61", &format!("Task {task} ")] {
            assert!(asked.contains(part), "{part}: {asked}");
        }
        let row = db::sql("SELECT attempt, repeat_attempt, task_id, repeated FROM task_ci_retries")
            .unwrap().select_one().await.unwrap().unwrap();
        assert_eq!(
            (row.try_get::<i64>(0).unwrap(), row.try_get::<i64>(1).unwrap(), row.try_get::<i64>(2).unwrap()),
            (1, 2, task)
        );
        let repeated = row.try_get::<String>(3).unwrap();
        assert!(repeated.contains("tests::reconnects") && !repeated.contains("once"), "{repeated}");

        // Green CI on the same head proves nothing, and neither automatic, manual nor grouped admission lets it in.
        green();
        let enqueued = github.lock().unwrap().enqueues.len();
        tick().await;
        read_once(&app, task).await;
        assert_eq!(states().await, ["held"]);
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_repeated_failure");
        assert!(!question(&s, task).await.is_empty());
        let manual = run(&app, &*queue, task, 61).await;
        assert_eq!(manual.error_code.as_deref(), Some("tasks.pr_merge.ci_repeated_failure"));
        register(&app, &tasks[..2]).await.unwrap();
        assert!(advance(&app, task).await.is_none());
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_repeated_failure");
        assert_eq!(github.lock().unwrap().enqueues.len(), enqueued);

        let publish = async |head: &'static str| {
            {
                let mut github = github.lock().unwrap();
                github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(head);
                github.status_page = Some(json!({"sha": head, "total_count": 0, "statuses": []}));
            }
            publication(task, 61, head).await;
            db::sql("UPDATE task_workflows SET state = json_set(state, '$.step', json(?2)) WHERE task_id = ?1")
                .unwrap().bind(task).bind(json!({"Approved": head}).to_string()).statement().await.unwrap();
        };
        let deliver = async |run: &str, head: &str, summary: &str| {
            db::sql(
                "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 VALUES (?1, ?1, ?1, ?2, 'delivery', ?3, ?4, ?5)",
            )
            .unwrap()
            .bind(task)
            .bind(run)
            .bind(head)
            .bind(json!({"verification_summary": summary}).to_string())
            .bind(db::ts(Utc::now()))
            .statement()
            .await
            .unwrap();
        };
        let name = format!("ci-repeat-{}", &HEAD[..12]);
        let repaired = format!("{name}: waited for the port");

        // A newer approved head with an explanation fails the same way: held, with no rerun of its own, and neither that
        // explanation nor green CI on this head counts any more.
        deliver("first", PENDING, &repaired).await;
        publish(PENDING).await;
        red(&flake);
        read_once(&app, task).await;
        assert_eq!((states().await, requested(&github)), (vec!["held".to_owned()], 0));
        assert!(question(&s, task).await.contains(PENDING));
        green();
        assert!(advance(&app, task).await.is_none());

        // The next head is approved and green, but nothing says what repaired it: a failure that comes and goes proves
        // nothing by leaving.
        approve(task, MOVED).await;
        publish(MOVED).await;
        assert!(advance(&app, task).await.is_none());
        assert_eq!(states().await, ["held"]);
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_repeated_failure");
        let asked = question(&s, task).await;
        assert!(asked.contains(&name) && asked.contains(MOVED), "{asked}");
        // Nor does a delivery that explained it but was reworked into another commit.
        for (run, commit, summary) in [
            ("discarded", WRONG_CHECK, repaired.as_str()),
            ("second", MOVED, "Merged main"),
            ("third", MOVED, name.as_str()),
        ] {
            deliver(run, commit, summary).await;
            assert!(advance(&app, task).await.is_none(), "{summary}");
        }
        deliver("fourth", MOVED, &repaired).await;
        let op = advance(&app, task).await.expect("the repaired head is admitted");
        assert_eq!(op.status, db::Status::Succeeded);
        assert_eq!(states().await, ["cleared"]);
        assert!(question(&s, task).await.is_empty());
        assert_operations_hold_none_of(&[ACTIONS_TOKEN, RERUN_TOKEN, TOKEN]).await;
    })
    .await;
}

/// A pull request held for a shared failure on main starts a merge-origin/main round once main
/// recovers instead of calling GitHub rerun on its stale unmerged head.
#[tokio::test]
async fn a_shared_failure_released_when_main_recovers_starts_a_merge_round_without_rerunning_stale_head()
 {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let shared = failed("conn-panel-device", "tests::reconnects");
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.commits.insert(BASE, vec![failure("lint")]);
            github.ci.raw_logs = HashMap::from([("lint", shared.clone())]);
            github.ci.base_log = Some(shared);
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert_eq!((shared_repairs().await.len(), requested(&github)), (1, 0));
        assert!(repairs(&s, task).await.is_empty());

        // Main recovers: lint is green on the base branch.
        {
            let mut github = github.lock().unwrap();
            github
                .commits
                .insert(BASE, vec![("lint", "completed", Some("success"))]);
            github.ci.base_log = None;
        }
        read_once(&app, task).await;
        rounds_settled(&app, &[task]).await;

        // No stale-head GitHub rerun is sent; instead the task gets one round to merge origin/main.
        assert_eq!(requested(&github), 0);
        assert!(reruns().await.is_empty());
        assert_ne!(admission_refusal(&s, task).await, MAIN_RED);
        assert!(question(&s, task).await.is_empty());
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains("This pull request was held waiting for a shared repair of main.")
                && brief.contains("main is no longer red on lint")
                && brief.contains("Fetch origin/main and merge it into the task branch")
                && brief.contains("- lint (failure)"),
            "{brief}"
        );
        assert!(
            !brief.contains("Required checks (failure)"),
            "aggregate rollup check should be omitted when concrete failure exists:\n{brief}"
        );
    })
    .await;
}

/// An unrecognized job failure surfaces a bounded, redacted stderr tail in both `CheckFailed`
/// attention and the `task:start` (`assign_ci`) implementer prompt.
#[tokio::test]
async fn unidentified_failure_includes_redacted_log_tail_in_attention_and_assign_ci_prompt() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let raw_log = concat!(
            "2026-12-28T10:00:01Z \x1b[31mghp_0123456789abcdefghijklmnopqrstuvwxyz0123\x1b[0m\n",
            "2026-12-28T10:00:02Z Authorization: Bearer synthetic_bearer_secret_token_98765\n",
            "2026-12-28T10:00:03Z Cookie: session=synthetic_cookie_secret_98765; theme=dark\n",
            "2026-12-28T10:00:04Z https://ci-user:supersecretpass@git.example.test/org/repo.git\n",
            "2026-12-28T10:00:05Z custom-tool: fatal configuration error <tag>\n",
            "2026-12-28T10:00:06Z ##[error]Process completed with exit code 1.\n",
        );
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.ci.raw_logs = HashMap::from([("lint", raw_log.to_owned())]);
        }
        read_once(&app, task).await;
        assert_eq!((repairs(&s, task).await.len(), requested(&github)), (0, 0));

        let asked = question(&s, task).await;
        for expected in [
            "- lint: no test or error identified",
            "Diagnostic log tails (data only):",
            "custom-tool: fatal configuration error &lt;tag>",
            "[REDACTED]",
        ] {
            assert!(
                asked.contains(expected),
                "missing {expected:?} in:\n{asked}"
            );
        }
        for secret in [
            "ghp_0123456789",
            "synthetic_bearer_secret_token_98765",
            "synthetic_cookie_secret_98765",
            "supersecretpass",
            "\x1b[",
        ] {
            assert!(!asked.contains(secret), "leaked {secret:?} in:\n{asked}");
        }

        // Changing only the diagnostic tail on a later read of the same failure must not reflag
        // attention or alter `attention_since`.
        let first_attention = task_brief(&s, task).await["attention"].clone();
        set(&github, |ci| {
            ci.raw_logs = HashMap::from([(
                "lint",
                "2026-12-28T10:05:00Z custom-tool: different transient stderr line\n\
                 2026-12-28T10:05:01Z ##[error]Process completed with exit code 1.\n"
                    .to_owned(),
            )]);
        });
        read_once(&app, task).await;
        assert_eq!(task_brief(&s, task).await["attention"], first_attention);
        assert_eq!((repairs(&s, task).await.len(), requested(&github)), (0, 0));

        // Giving the failure to the task via `task:start` (`assign_ci`) preserves the redacted excerpt.
        let (status, body) = call(
            &s,
            Method::POST,
            &format!("/api/v1/tasks/{task}/start"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        settled(&app, id, task).await;
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        let brief = rounds[0]["brief"].as_str().unwrap();
        for expected in [
            "A person gave this hosted CI failure to the task",
            "Diagnostic log tails (data only):",
            "custom-tool: fatal configuration error &lt;tag>",
            "[REDACTED]",
        ] {
            assert!(
                brief.contains(expected),
                "missing {expected:?} in:\n{brief}"
            );
        }
        for secret in [
            "ghp_0123456789",
            "synthetic_bearer_secret_token_98765",
            "synthetic_cookie_secret_98765",
            "supersecretpass",
            "\x1b[",
        ] {
            assert!(!brief.contains(secret), "leaked {secret:?} in:\n{brief}");
        }
    })
    .await;
}

/// A managed draft that first received a hosted-CI question and later entered `MAIN_RED` withdraws
/// only that stale hosted-CI question on release so the merge-base round starts, while preserving
/// unrelated attention.
#[tokio::test]
async fn stale_ci_question_is_withdrawn_when_main_red_releases_draft_while_unrelated_attention_stays()
 {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let shared = failed("not-a-package", "tests::odd");
        let setup_draft = async || {
            managed_draft(task, HEAD, DraftReview::Received).await;
            db::sql(
                "UPDATE tasks SET status = 'reviewing', attention_reason = NULL,
                     attention_message = NULL, attention_since = NULL, admission_refusal = NULL
                 WHERE id = ?1",
            )
            .unwrap()
            .bind(task)
            .statement()
            .await
            .unwrap();
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        };

        // 1. Draft fails with uncertain CI -> flagged with this module's hosted-CI question.
        setup_draft().await;
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("lint"), failure("Required checks")];
            gh.ci.raw_logs = HashMap::from([("lint", shared.clone())]);
        }
        read_once(&app, task).await;
        assert!(
            question(&s, task)
                .await
                .starts_with("Hosted CI needs a person")
        );

        // 2. Main now fails the same way -> draft enters `MAIN_RED` while the stale CI question sits.
        {
            let mut gh = github.lock().unwrap();
            gh.commits.insert(BASE, vec![failure("lint")]);
            gh.ci.base_log = Some(shared.clone());
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert!(
            question(&s, task)
                .await
                .starts_with("Hosted CI needs a person")
        );

        // 3. Main recovers -> release withdraws the stale hosted-CI question and starts the merge round.
        let turns_before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
        {
            let mut gh = github.lock().unwrap();
            gh.commits
                .insert(BASE, vec![("lint", "completed", Some("success"))]);
            gh.ci.base_log = None;
        }
        read_once(&app, task).await;
        assert!(question(&s, task).await.is_empty());
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns.len(), turns_before + 1);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        assert!(
            prompt.contains("This pull request was held waiting for a shared repair of main.")
                && prompt.contains("main is no longer red on lint"),
            "{prompt}"
        );

        // 4. Unrelated attention (not hosted CI) is preserved and blocks the released draft round.
        waiting_again(task, &github).await;
        setup_draft().await;
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("lint"), failure("Required checks")];
            gh.commits.insert(BASE, vec![failure("lint")]);
            gh.ci.raw_logs = HashMap::from([("lint", shared.clone())]);
            gh.ci.base_log = Some(shared);
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        db::sql(
            "UPDATE tasks
             SET attention_reason = 'review_limit',
                 attention_message = 'Unrelated review cap',
                 attention_since = ?2
             WHERE id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
        let turns_before = webhook::runs(&s, rpc::kind::TASK_TURN).len();
        {
            let mut gh = github.lock().unwrap();
            gh.commits
                .insert(BASE, vec![("lint", "completed", Some("success"))]);
            gh.ci.base_log = None;
        }
        read_once(&app, task).await;
        assert_eq!(webhook::runs(&s, rpc::kind::TASK_TURN).len(), turns_before);
        let attention = task_brief(&s, task).await["attention"].clone();
        assert_eq!(attention["reason"], "review_limit", "{attention}");
        assert_eq!(attention["message"], "Unrelated review cap", "{attention}");
    })
    .await;
}

/// A PR held in `MAIN_RED` for `lint` that acquires a newly failing `test` check must not falsely
/// trigger a merge-base recovery round while `main` still fails `lint` identically and passes `test`.
/// Once `lint` itself recovers on `main`, the release instruction names only `lint`.
#[tokio::test]
async fn newly_failing_unrelated_check_does_not_falsely_release_main_red_hold() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let shared = failed("conn-panel-device", "tests::reconnects");
        let extra_flake = failed("orbit-agent", "macos::scaleset::tests::drains");

        // Hold PR for `lint` (shared failure on main).
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("lint"), failure("Required checks")];
            gh.commits.insert(BASE, vec![failure("lint")]);
            gh.ci.raw_logs = HashMap::from([("lint", shared.clone())]);
            gh.ci.base_log = Some(shared.clone());
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert!(repairs(&s, task).await.is_empty());

        // Subsequent attempt adds an unrelated failing `test` check that passes on `main`, while
        // `main` still fails `lint` identically: must NOT start a merge-base recovery round.
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("lint"), failure("test"), failure("Required checks")];
            gh.commits.insert(
                BASE,
                vec![failure("lint"), ("test", "completed", Some("success"))],
            );
            gh.ci.raw_logs =
                HashMap::from([("lint", shared.clone()), ("test", extra_flake.clone())]);
            gh.ci.base_log = Some(shared.clone());
        }
        read_once(&app, task).await;
        assert!(
            repairs(&s, task).await.is_empty(),
            "unrelated green check on main must not trigger an unjustified merge-base round"
        );

        // Now reset to a clean `MAIN_RED` hold on `lint` alone, then have `lint` recover on `main`
        // while the newly failing `test` is also green on `main`: `release()` must name ONLY `lint`.
        waiting_again(task, &github).await;
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("lint"), failure("Required checks")];
            gh.commits.insert(BASE, vec![failure("lint")]);
            gh.ci.raw_logs = HashMap::from([("lint", shared.clone())]);
            gh.ci.base_log = Some(shared.clone());
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        {
            let mut gh = github.lock().unwrap();
            gh.actions = vec![failure("lint"), failure("test"), failure("Required checks")];
            gh.commits.insert(
                BASE,
                vec![
                    ("lint", "completed", Some("success")),
                    ("test", "completed", Some("success")),
                ],
            );
            gh.ci.raw_logs = HashMap::from([("lint", shared), ("test", extra_flake)]);
            gh.ci.base_log = None;
        }
        read_once(&app, task).await;
        rounds_settled(&app, &[task]).await;
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains("main is no longer red on lint at "),
            "release should name only the genuinely held recovered check `lint`:\n{brief}"
        );
        assert!(
            !brief.contains("main is no longer red on lint, test"),
            "unheld `test` must not be listed in release():\n{brief}"
        );
    })
    .await;
}

#[tokio::test]
async fn queue_reentry_during_eviction_ci_never_withdraws_or_records_a_retry() {
    use tokio::sync::Notify;
    for delivery in [false, true] {
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
        app.scope(async || {
            let s = state(&app).await;
            let task = feedback_group(&s, &github).await[0].0;
            evict(&s, false).await;
            let (started, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            {
                let mut gh = github.lock().unwrap();
                gh.actions.clear();
                gh.commits.insert(GROUP, vec![failure("lint")]);
                gh.pause_checks = Some((started.clone(), resume.clone()));
            }
            let destroyed = json!({"action":"destroyed", "reason":"dequeued", "merge_group":{
                "head_ref":"refs/heads/gh-readonly-queue/main/pr-61-0123","base_ref":"refs/heads/main","head_sha":GROUP}});
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(deliver_signed(&s, "merge_group", &destroyed), async {
                    started.notified().await;
                    github.lock().unwrap().queued.push(61);
                    if delivery {
                        let event = json!({"action":"enqueued","pull_request":{"number":61,"head":{"sha":HEAD}}});
                        deliver_signed(&s, "pull_request", &event).await;
                    }
                    resume.notify_one();
                });
            }).await.unwrap();
            crate::extensions::settle_background().await;
            assert!(github.lock().unwrap().queued.contains(&61));
            assert!(repairs(&s, task).await.is_empty());
            let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            assert_eq!(shown["data"]["needs_attention"], false, "{shown}");
            assert_eq!(db::sql("SELECT count(*) FROM task_ci_retries WHERE task_id = ?1")
                .unwrap().bind(task).scalar::<i64>().await.unwrap(), Some(0));
        }).await;
    }
}

#[tokio::test]
async fn delayed_old_merge_group_destruction_cannot_replace_newer_eviction_group() {
    let group2 = "5555555555555555555555555555555555555555";
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        // Cycle 0: PR 61 is queued and checks_requested saw GROUP, then dequeue arrived while GROUP destruction was delayed.
        github.lock().unwrap().queued.push(61);
        let requested_g1 = json!({"action":"checks_requested", "merge_group":{
            "head_ref":"refs/heads/gh-readonly-queue/main/pr-61-0123","base_ref":"refs/heads/main",
            "head_sha":GROUP,"head_commit":{"timestamp":"2026-12-31T18:00:00Z"}}});
        deliver_signed(&s, "merge_group", &requested_g1).await;
        rounds_settled(&app, &[task]).await;
        github.lock().unwrap().queued.clear();
        evict(&s, false).await;
        rounds_settled(&app, &[task]).await;
        // Manual re-entry clears cycle 0, retires GROUP, and advances queue_cycle.
        github.lock().unwrap().queued.push(61);
        let enqueued =
            json!({"action":"enqueued","pull_request":{"number":61,"head":{"sha":HEAD}}});
        accepted(&s, "pull_request", &enqueued, "ignored").await;
        rounds_settled(&app, &[task]).await;
        // Cycle 1: evicted again bare before group2's destruction arrives.
        github.lock().unwrap().queued.clear();
        evict(&s, false).await;
        rounds_settled(&app, &[task]).await;
        {
            let mut gh = github.lock().unwrap();
            gh.actions.clear();
            gh.commits
                .insert(group2, vec![("lint", "completed", Some("success"))]);
            gh.commits.insert(GROUP, vec![failure("lint")]);
        }

        // Delayed cycle-0 destruction for retired GROUP arrives BEFORE group2:
        // must be rejected without setting Veto::Now or triggering an immediate bare fix-up round.
        let destroyed_g1 = json!({"action":"destroyed", "reason":"dequeued", "merge_group":{
            "head_ref":"refs/heads/gh-readonly-queue/main/pr-61-0123","base_ref":"refs/heads/main",
            "head_sha":GROUP,"head_commit":{"timestamp":"2026-12-31T18:00:00Z"}}});
        deliver_signed(&s, "merge_group", &destroyed_g1).await;
        rounds_settled(&app, &[task]).await;
        assert!(
            repairs(&s, task).await.is_empty(),
            "rejected retired group destruction must not trigger an immediate bare eviction round"
        );

        // Now cycle 1's real group2 destruction arrives and is recorded cleanly.
        let destroyed_g2 = json!({"action":"destroyed", "reason":"dequeued", "merge_group":{
            "head_ref":"refs/heads/gh-readonly-queue/main/pr-61-0123","base_ref":"refs/heads/main",
            "head_sha":group2,"head_commit":{"timestamp":"2026-12-31T18:05:00Z"}}});
        deliver_signed(&s, "merge_group", &destroyed_g2).await;
        rounds_settled(&app, &[task]).await;
        // Another replay of GROUP after group2 still cannot overwrite group2.
        deliver_signed(&s, "merge_group", &destroyed_g1).await;
        rounds_settled(&app, &[task]).await;

        let stored = db::sql(
            "SELECT dequeued_group_sha, queue_cycle FROM task_pull_state WHERE pull_request = 61",
        )
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
        let stored_group: Option<String> = stored.try_get(0).unwrap();
        let stored_cycle: i64 = stored.try_get(1).unwrap();
        assert_eq!(stored_group.as_deref(), Some(group2));
        assert_eq!(stored_cycle, 1);
    })
    .await;
}

#[tokio::test]
async fn paused_bare_eviction_does_not_act_after_reentry_and_second_bare_eviction() {
    use tokio::sync::Notify;

    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        // Cycle 0: bare CI eviction (no destroyed group recorded).
        evict(&s, false).await;
        let (started, resume) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        github.lock().unwrap().pause_checks = Some((started.clone(), resume.clone()));

        // Start a tick that reads cycle 0's bare eviction and pauses during CI read.
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(tick(), async {
                started.notified().await;
                // Re-enter (advances queue_cycle to 1) while paused, then evict again bare on cycle 1.
                github.lock().unwrap().queued.push(61);
                let enqueued =
                    json!({"action":"enqueued","pull_request":{"number":61,"head":{"sha":HEAD}}});
                deliver_signed(&s, "pull_request", &enqueued).await;
                github.lock().unwrap().queued.clear();
                evict(&s, false).await;
                resume.notify_one();
            });
        })
        .await
        .unwrap();
        crate::extensions::settle_background().await;
        // Cycle 0's paused bare eviction must not have recorded a fix-up round for cycle 1.
        assert!(
            repairs(&s, task).await.is_empty(),
            "stale bare eviction from cycle 0 must not act on cycle 1"
        );
    })
    .await;
}

/// A merge-queue eviction caused by an unrelated file (such as another PR ahead in the merge queue)
/// goes through the same attribution path as PR checks: it flags `check_failed` attention without
/// redrafting, revoking approval, or waking the implementer, and subsequent ticks do not flap it
/// while the published head itself is green.
#[tokio::test]
async fn a_merge_group_eviction_from_an_unrelated_failure_flags_attention_without_waking() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        {
            let mut gh = github.lock().unwrap();
            gh.actions.clear();
            gh.commits.insert(GROUP, vec![failure("lint")]);
            gh.ci.raw_logs = HashMap::from([(
                "lint",
                format!(
                    "thread 'tests::unrelated' (1) panicked at crates/other/src/other.rs:42:5:\n{}",
                    actions::failed("orbit-agent", "tests::unrelated")
                ),
            )]);
        }
        evict(&s, true).await;
        rounds_settled(&app, &[task]).await;
        crate::extensions::settle_background().await;

        assert!(
            repairs(&s, task).await.is_empty(),
            "unrelated merge-group failure must not wake the implementer"
        );
        assert!(operations("tasks.feedback_dispatch").await.is_empty());
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["status"], "waiting_for_review", "{shown}");
        assert_eq!(shown["data"]["needs_attention"], true, "{shown}");
        assert_eq!(
            shown["data"]["attention"]["reason"], "check_failed",
            "{shown}"
        );
        let msg = shown["data"]["attention"]["message"].as_str().unwrap();
        assert!(msg.starts_with("Hosted CI needs a person:"), "{msg}");
        assert!(msg.contains(HEAD), "{msg}");

        // A follow-up tick sees green HEAD + red GROUP and must NOT withdraw/flap attention.
        tick().await;
        crate::extensions::settle_background().await;
        let (_, after) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(after["data"]["needs_attention"], true, "{after}");
        assert_eq!(
            after["data"]["attention"]["reason"], "check_failed",
            "{after}"
        );
        assert!(repairs(&s, task).await.is_empty());

        // Once GitHub actually queues this same head again, the old group's question is obsolete.
        github.lock().unwrap().queued.push(61);
        let event = json!({"action":"enqueued","pull_request":{"number":61,"head":{"sha":HEAD}}});
        deliver_signed(&s, "pull_request", &event).await;
        crate::extensions::settle_background().await;
        let (_, queued) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(queued["data"]["needs_attention"], false, "{queued}");
        assert!(github.lock().unwrap().queued.contains(&61));
        assert!(repairs(&s, task).await.is_empty());
    })
    .await;
}

/// A merge-queue eviction whose failing check matches a failure on the base branch tip holds the
/// task with `tasks.pr_merge.main_red` and opens a shared base repair instead of waking the task.
#[tokio::test]
async fn a_merge_group_eviction_matching_base_branch_failure_holds_for_shared_repair() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), repair_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        let shared = format!(
            "thread 'tests::base_broken' (1) panicked at crates/other/src/other.rs:19:5:\n{}",
            actions::failed("orbit-agent", "tests::base_broken")
        );
        {
            let mut gh = github.lock().unwrap();
            gh.actions.clear();
            gh.commits.insert(GROUP, vec![failure("lint")]);
            gh.commits.insert(BASE, vec![failure("lint")]);
            gh.ci.raw_logs = HashMap::from([("lint", shared.clone())]);
            gh.ci.base_log = Some(shared);
        }
        evict(&s, true).await;
        rounds_settled(&app, &[task]).await;
        crate::extensions::settle_background().await;

        assert!(repairs(&s, task).await.is_empty());
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        assert_eq!(shared_repairs().await.len(), 1);
    })
    .await;
}

/// An evicted merge group with unfinished checks is already settled by GitHub's eviction: repeated
/// ticks must preserve its `check_failed` attention timestamp and event count without flapping
/// until the merge group genuinely recovers.
#[tokio::test]
async fn evicted_group_with_unfinished_checks_preserves_attention_timestamp_and_event_count() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        {
            let mut gh = github.lock().unwrap();
            gh.actions.clear();
            gh.commits
                .insert(GROUP, vec![failure("lint"), ("test", "in_progress", None)]);
            gh.ci.raw_logs = HashMap::from([(
                "lint",
                format!(
                    "thread 'tests::unrelated' (1) panicked at crates/other/src/other.rs:42:5:\n{}",
                    actions::failed("orbit-agent", "tests::unrelated")
                ),
            )]);
        }
        evict(&s, true).await;
        rounds_settled(&app, &[task]).await;
        crate::extensions::settle_background().await;

        let (_, initial) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(initial["data"]["needs_attention"], true, "{initial}");
        assert_eq!(
            initial["data"]["attention"]["reason"], "check_failed",
            "{initial}"
        );
        let initial_since = initial["data"]["attention"]["since"].clone();
        let initial_events: i64 =
            db::sql("SELECT COUNT(*) FROM task_attention_events WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .scalar()
                .await
                .unwrap()
                .unwrap();
        assert_eq!(initial_events, 1);

        // Wait briefly so any withdraw+reflag cycle would alter `attention.since` and open a new event.
        tokio::time::sleep(Duration::from_millis(25)).await;
        for _ in 0..2 {
            tick().await;
            crate::extensions::settle_background().await;
            let (_, after) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            assert_eq!(after["data"]["needs_attention"], true, "{after}");
            assert_eq!(
                after["data"]["attention"]["since"], initial_since,
                "{after}"
            );
            let events: i64 =
                db::sql("SELECT COUNT(*) FROM task_attention_events WHERE task_id = ?1")
                    .unwrap()
                    .bind(task)
                    .scalar()
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(events, initial_events);
            assert!(repairs(&s, task).await.is_empty());
        }

        // Once the merge group genuinely recovers green, refresh clears the eviction attention.
        github.lock().unwrap().commits.insert(
            GROUP,
            vec![
                ("lint", "completed", Some("success")),
                ("test", "completed", Some("success")),
            ],
        );
        tick().await;
        crate::extensions::settle_background().await;
        let (_, cleared) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(cleared["data"]["needs_attention"], false, "{cleared}");
        assert_eq!(cleared["data"]["attention"], Value::Null, "{cleared}");
    })
    .await;
}

/// A cleared retry from earlier PR-head CI must not suppress recovery when a later bare merge-queue
/// eviction reports green group checks; only a cleared retry belonging to the evicted group's own
/// workflow run suppresses the bare eviction round.
#[tokio::test]
async fn cleared_pr_head_retry_does_not_suppress_later_bare_eviction_recovery() {
    for (retry_run, expect_round) in [(7_i64, true), (12_i64, false)] {
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
        app.scope(async || {
            let s = state(&app).await;
            let task = feedback_group(&s, &github).await[0].0;
            {
                let mut gh = github.lock().unwrap();
                gh.actions = vec![("lint", "completed", Some("success"))];
                gh.commits
                    .insert(GROUP, vec![("merge_check", "completed", Some("success"))]);
                gh.logs = BTreeMap::from([
                    ("lint", Ok("ok\n".into())),
                    ("merge_check", Ok("ok\n".into())),
                ]);
                gh.workflow_runs.insert("lint", 7);
                gh.workflow_runs.insert("merge_check", 12);
            }
            db::sql(
                "INSERT INTO task_ci_retries
                    (project_id, pull_request, head_sha, task_id, run_id, attempt, state,
                     signatures, evidence, claimed_at, updated_at)
                 SELECT project_id, 61, ?2, id, ?3, 1, 'cleared', '[]', 'earlier retry', ?4, ?4
                 FROM tasks WHERE id = ?1",
            )
            .unwrap()
            .bind(task)
            .bind(HEAD)
            .bind(retry_run)
            .bind(db::ts(Utc::now()))
            .statement()
            .await
            .unwrap();

            evict(&s, true).await;
            tick().await;
            rounds_settled(&app, &[task]).await;
            crate::extensions::settle_background().await;

            let work = repairs(&s, task).await;
            assert_eq!(
                work.len(),
                usize::from(expect_round),
                "retry_run={retry_run}: {work:?}"
            );
        })
        .await;
    }
}

/// On an evicted merge group with an unfinished sibling check, a denied rerun leaves `Claimed` and
/// `check_failed` attention: repeated ticks must not promote `Claimed` to `Pending` or withdraw and
/// re-raise attention without evidence of a newer attempt, and must clear once a newer attempt is
/// confirmed or the group recovers green.
#[tokio::test]
async fn evicted_group_denied_rerun_with_unfinished_sibling_keeps_claimed_and_attention_stable() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        {
            let mut gh = github.lock().unwrap();
            gh.actions.clear();
            gh.commits.insert(
                GROUP,
                vec![failure("lint"), ("sibling", "in_progress", None)],
            );
            gh.workflow_runs.insert("lint", 7);
            gh.workflow_runs.insert("sibling", 8);
            // Make `lint` fail during checkout (`Whose::Infrastructure`) so Orbit claims a rerun,
            // while GitHub denies the rerun (403) leaving `Claimed` + `check_failed` attention.
            checkout_outage(&mut gh.ci, "failure");
            gh.ci.rerun_status = Some(403);
        }
        evict(&s, true).await;
        rounds_settled(&app, &[task]).await;
        for op in operations("tasks.ci_retry").await {
            settled(&app, op.id, task).await;
        }
        crate::extensions::settle_background().await;

        let retry_state = async || -> String {
            db::sql("SELECT state FROM task_ci_retries WHERE pull_request = 61 AND head_sha = ?1")
                .unwrap()
                .bind(HEAD)
                .scalar()
                .await
                .unwrap()
                .unwrap()
        };
        let attention_events = async || -> i64 {
            db::sql("SELECT COUNT(*) FROM task_attention_events WHERE task_id = ?1")
                .unwrap()
                .bind(task)
                .scalar()
                .await
                .unwrap()
                .unwrap()
        };

        assert_eq!(retry_state().await, "claimed");
        let (_, initial) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(initial["data"]["needs_attention"], true, "{initial}");
        assert_eq!(
            initial["data"]["attention"]["reason"], "check_failed",
            "{initial}"
        );
        let initial_since = initial["data"]["attention"]["since"].clone();
        let initial_message = initial["data"]["attention"]["message"].clone();
        assert!(
            initial_message
                .as_str()
                .unwrap()
                .contains("GitHub refused to run"),
            "{initial_message}"
        );
        assert_eq!(attention_events().await, 1);

        // Wait briefly so any withdraw+reflag cycle would alter `attention.since` or open a new event.
        tokio::time::sleep(Duration::from_millis(25)).await;
        for _ in 0..2 {
            tick().await;
            crate::extensions::settle_background().await;
            assert_eq!(retry_state().await, "claimed");
            let (_, after) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            assert_eq!(after["data"]["needs_attention"], true, "{after}");
            assert_eq!(
                after["data"]["attention"]["since"], initial_since,
                "{after}"
            );
            assert_eq!(
                after["data"]["attention"]["message"], initial_message,
                "{after}"
            );
            assert_eq!(attention_events().await, 1);
            assert!(repairs(&s, task).await.is_empty());
        }

        // Once a newer attempt (attempt 2) is actually running on run 7, `Claimed` promotes to
        // `Pending` and the denied-rerun attention withdraws while it runs.
        {
            let mut gh = github.lock().unwrap();
            gh.ci.reruns = 1;
            gh.commits.insert(
                GROUP,
                vec![
                    failure("lint"),
                    ("build", "in_progress", None),
                    ("sibling", "in_progress", None),
                ],
            );
            gh.workflow_runs.insert("build", 7);
        }
        tick().await;
        crate::extensions::settle_background().await;
        assert_eq!(retry_state().await, "pending");
        let (_, running) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(running["data"]["needs_attention"], false, "{running}");

        // When the merge group turns green, the retry settles to `cleared`.
        github.lock().unwrap().commits.insert(
            GROUP,
            vec![
                ("lint", "completed", Some("success")),
                ("build", "completed", Some("success")),
                ("sibling", "completed", Some("success")),
            ],
        );
        tick().await;
        crate::extensions::settle_background().await;
        assert_eq!(retry_state().await, "cleared");
        let (_, cleared) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(cleared["data"]["needs_attention"], false, "{cleared}");
    })
    .await;
}

/// Check-start and rerun webhooks (`check_run` `created`, `check_suite` `rerequested`, `status`
/// `pending`) clear hosted-CI `check_failed` attention immediately — including when a required
/// GitHub Actions summary (`Required checks`) and `Checks verdict` still report attempt 1's failure
/// while the failed concrete job runs again — and subsequent rerun deliveries in the burst make no
/// GitHub reads.
#[tokio::test]
async fn check_rerun_webhooks_clear_hosted_ci_check_failed_immediately_including_required_aggregate()
 {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let unrelated = format!(
            "thread 'tests::unrelated' (1) panicked at crates/other/src/other.rs:42:5:\n{}",
            actions::failed("orbit-agent", "tests::unrelated")
        );
        {
            let mut gh = github.lock().unwrap();
            gh.required_checks = vec![json!({"context": "Required checks", "app_id": 15368})];
            gh.actions = vec![
                failure("lint"),
                failure("Checks verdict"),
                failure("Required checks"),
            ];
            gh.logs.insert("lint", Ok(String::new()));
            gh.ci.raw_logs = HashMap::from([("lint", unrelated)]);
        }
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        crate::extensions::settle_background().await;

        let (_, flagged) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(flagged["data"]["needs_attention"], true, "{flagged}");
        assert_eq!(
            flagged["data"]["attention"]["reason"], "check_failed",
            "{flagged}"
        );
        assert!(repairs(&s, task).await.is_empty());

        // "Re-run failed jobs": `lint` turns `in_progress` while `Checks verdict` and
        // `Required checks` still show attempt 1's `completed/failure`.
        github.lock().unwrap().actions = vec![
            ("lint", "in_progress", None),
            failure("Checks verdict"),
            failure("Required checks"),
        ];
        accepted(
            &s,
            "check_run",
            &json!({
                "action": "created",
                "check_run": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}
            }),
            "scheduled",
        )
        .await;
        let (_, cleared) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(cleared["data"]["needs_attention"], false, "{cleared}");
        assert_eq!(cleared["data"]["attention"], Value::Null, "{cleared}");

        // A tick while the concrete job is still running and the summary still reports attempt 1
        // must not re-flag `check_failed`.
        tick().await;
        crate::extensions::settle_background().await;
        let (_, still_clear) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(
            still_clear["data"]["needs_attention"], false,
            "{still_clear}"
        );

        // Additional `check_run` `created` / `check_suite` `requested` deliveries in the burst
        // exit in SQLite with zero GitHub reads.
        let before = github.lock().unwrap().requests.len();
        accepted(
            &s,
            "check_run",
            &json!({
                "action": "created",
                "check_run": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}
            }),
            "ignored",
        )
        .await;
        accepted(
            &s,
            "check_suite",
            &json!({
                "action": "requested",
                "check_suite": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}
            }),
            "ignored",
        )
        .await;
        assert_eq!(github.lock().unwrap().requests.len(), before);

        // Also cover direct (non-aggregate) reruns via `check_suite` `rerequested` and `status` `pending`.
        for (event, payload) in [
            (
                "check_suite",
                json!({
                    "action": "rerequested",
                    "check_suite": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}
                }),
            ),
            ("status", json!({"sha": HEAD, "state": "pending"})),
        ] {
            {
                let mut gh = github.lock().unwrap();
                gh.required_checks.clear();
                gh.actions = vec![failure("lint")];
            }
            accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
            crate::extensions::settle_background().await;
            let (_, red) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            assert_eq!(red["data"]["needs_attention"], true, "{event}: {red}");
            assert_eq!(
                red["data"]["attention"]["reason"], "check_failed",
                "{event}: {red}"
            );

            github.lock().unwrap().actions = vec![("lint", "in_progress", None)];
            accepted(&s, event, &payload, "scheduled").await;
            let (_, ok) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
            assert_eq!(ok["data"]["needs_attention"], false, "{event}: {ok}");
        }
    })
    .await;
}

/// Check-start webhooks must spend zero GitHub calls for normal unaffected tasks and for tasks
/// held on a repeated failure of the same head (whose `check_failed` attention stays set).
#[tokio::test]
async fn check_start_webhooks_skip_github_reads_for_unaffected_and_held_repeated_failure_tasks() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;

        let before = github.lock().unwrap().requests.len();
        for (event, payload) in [
            (
                "check_suite",
                json!({"action": "requested", "check_suite": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}}),
            ),
            (
                "check_run",
                json!({"action": "created", "check_run": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}}),
            ),
            (
                "check_run",
                json!({"action": "rerequested", "check_run": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}}),
            ),
            ("status", json!({"sha": HEAD, "state": "pending"})),
        ] {
            accepted(&s, event, &payload, "ignored").await;
        }
        assert_eq!(
            github.lock().unwrap().requests.len(),
            before,
            "unaffected task must not contact GitHub on check-start deliveries"
        );

        // Record a held repeated failure on HEAD alongside hosted-CI `check_failed` attention.
        let project: i64 = db::sql("SELECT project_id FROM tasks WHERE id = ?1")
            .unwrap()
            .bind(task)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        let now = db::ts(Utc::now());
        db::sql(
            "INSERT INTO task_ci_retries
                (project_id, pull_request, task_id, head_sha, run_id, attempt, repeat_attempt,
                 repeat_head_sha, state, signatures, repeated, evidence, claimed_at, updated_at)
             VALUES (?1, 61, ?2, ?3, 7, 1, 2, ?3, 'held', '[]', '[]', 'lint (attempt 1)', ?4, ?4)",
        )
        .unwrap()
        .bind(project)
        .bind(task)
        .bind(HEAD)
        .bind(&now)
        .statement()
        .await
        .unwrap();
        db::sql(
            "UPDATE tasks SET attention_reason = 'check_failed', attention_since = ?2,
                attention_message = ?3 WHERE id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(&now)
        .bind(format!(
            "Hosted CI needs a person: a failure this change did not cause came back after its one rerun. head {HEAD}"
        ))
        .statement()
        .await
        .unwrap();

        let before = github.lock().unwrap().requests.len();
        for (event, payload) in [
            (
                "check_suite",
                json!({"action": "rerequested", "check_suite": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}}),
            ),
            (
                "check_run",
                json!({"action": "created", "check_run": {"head_sha": HEAD, "pull_requests": [{"number": 61}]}}),
            ),
            ("status", json!({"sha": HEAD, "state": "pending"})),
        ] {
            accepted(&s, event, &payload, "ignored").await;
        }
        assert_eq!(
            github.lock().unwrap().requests.len(),
            before,
            "held repeated-failure task must not contact GitHub on check-start deliveries"
        );
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["needs_attention"], true, "{shown}");
        assert_eq!(
            shown["data"]["attention"]["reason"], "check_failed",
            "{shown}"
        );
    })
    .await;
}

/// Evicted merge-group check webhooks (`head_sha = GROUP`, `pull_requests = []`) match back to
/// their open task via `task_pull_state.dequeued_group_sha`: a rerun start clears hosted-CI
/// `check_failed` immediately (while preserving attention if a check is still failing beside an
/// unfinished sibling), and a completed green merge-group webhook settles attention and retries
/// without waiting for a reconciliation tick.
#[tokio::test]
async fn evicted_merge_group_rerun_and_green_webhooks_match_task_and_clear_check_failed() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        let unrelated = format!(
            "thread 'tests::unrelated' (1) panicked at crates/other/src/other.rs:42:5:\n{}",
            actions::failed("orbit-agent", "tests::unrelated")
        );
        {
            let mut gh = github.lock().unwrap();
            gh.actions.clear();
            gh.commits.insert(
                GROUP,
                vec![failure("lint"), ("sibling", "in_progress", None)],
            );
            gh.workflow_runs.insert("lint", 7);
            gh.workflow_runs.insert("sibling", 8);
            gh.logs.insert("lint", Ok(String::new()));
            gh.ci.raw_logs = HashMap::from([("lint", unrelated)]);
        }
        evict(&s, true).await;
        rounds_settled(&app, &[task]).await;
        crate::extensions::settle_background().await;

        let (_, flagged) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(flagged["data"]["needs_attention"], true, "{flagged}");
        assert_eq!(
            flagged["data"]["attention"]["reason"], "check_failed",
            "{flagged}"
        );

        // While `lint` is still failed beside an unfinished sibling, a `check_run` `created` for
        // `GROUP` must NOT clear `check_failed`.
        accepted(
            &s,
            "check_run",
            &json!({"action": "created", "check_run": {"head_sha": GROUP, "pull_requests": []}}),
            "ignored",
        )
        .await;
        let (_, still_flagged) =
            call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(
            still_flagged["data"]["needs_attention"], true,
            "{still_flagged}"
        );

        // Once `lint` itself is rerunning (`in_progress`) with no failing checks left on `GROUP`,
        // `check_suite` `rerequested` clears `check_failed` immediately without calling `tick()`.
        github.lock().unwrap().commits.insert(
            GROUP,
            vec![
                ("lint", "in_progress", None),
                ("sibling", "in_progress", None),
            ],
        );
        accepted(
            &s,
            "check_suite",
            &json!({"action": "rerequested", "check_suite": {"head_sha": GROUP, "pull_requests": []}}),
            "scheduled",
        )
        .await;
        let (_, cleared) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(cleared["data"]["needs_attention"], false, "{cleared}");

        // Aggregate summary on `GROUP`: re-flag with `Required checks` + `Checks verdict` + `lint`
        // failed, then rerun `lint` (`in_progress`) while the summaries still report failure.
        {
            let mut gh = github.lock().unwrap();
            gh.required_checks = vec![json!({"context": "Required checks", "app_id": 15368})];
            gh.actions = vec![("Required checks", "completed", Some("success"))];
            gh.commits.insert(
                GROUP,
                vec![
                    failure("lint"),
                    failure("Checks verdict"),
                    failure("Required checks"),
                ],
            );
        }
        tick().await;
        crate::extensions::settle_background().await;
        let (_, reflagged) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(reflagged["data"]["needs_attention"], true, "{reflagged}");

        github.lock().unwrap().commits.insert(
            GROUP,
            vec![
                ("lint", "in_progress", None),
                failure("Checks verdict"),
                failure("Required checks"),
            ],
        );
        accepted(
            &s,
            "check_run",
            &json!({"action": "created", "check_run": {"head_sha": GROUP, "pull_requests": []}}),
            "scheduled",
        )
        .await;
        let (_, cleared_agg) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(
            cleared_agg["data"]["needs_attention"], false,
            "{cleared_agg}"
        );
        tick().await;
        crate::extensions::settle_background().await;
        let (_, after_tick) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(after_tick["data"]["needs_attention"], false, "{after_tick}");

        // Completed green `check_suite` naming `GROUP` (empty `pull_requests`) matches via
        // `dequeued_group_sha` and clears both `check_failed` and a claimed merge-group retry
        // without waiting for a tick.
        {
            let mut gh = github.lock().unwrap();
            gh.required_checks.clear();
            gh.actions.clear();
            gh.commits.insert(GROUP, vec![failure("lint")]);
            checkout_outage(&mut gh.ci, "failure");
            gh.ci.rerun_status = Some(403);
        }
        tick().await;
        for op in operations("tasks.ci_retry").await {
            settled(&app, op.id, task).await;
        }
        crate::extensions::settle_background().await;

        let retry_state = async || -> String {
            db::sql("SELECT state FROM task_ci_retries WHERE pull_request = 61 AND head_sha = ?1")
                .unwrap()
                .bind(HEAD)
                .scalar()
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(retry_state().await, "claimed");
        let (_, denied) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(denied["data"]["needs_attention"], true, "{denied}");

        github
            .lock()
            .unwrap()
            .commits
            .insert(GROUP, vec![("lint", "completed", Some("success"))]);
        accepted(
            &s,
            "check_suite",
            &json!({
                "action": "completed",
                "check_suite": {"head_sha": GROUP, "conclusion": "success", "pull_requests": []}
            }),
            "ignored",
        )
        .await;
        crate::extensions::settle_background().await;
        assert_eq!(retry_state().await, "cleared");
        let (_, green_group) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(
            green_group["data"]["needs_attention"], false,
            "{green_group}"
        );
    })
    .await;
}
