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

pub(super) async fn task_brief(s: &TestState, task: i64) -> Value {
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
        assert_eq!(requested(&github), 1);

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

/// Once a shared repair ends, the pull requests that waited keep waiting while main's checks run. Then each is decided
/// again: a failure that was main's starts no round.
#[tokio::test]
async fn pull_requests_held_by_an_ended_repair_wait_for_main_to_settle_then_are_decided_again() {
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
        // The failure is still not theirs: main's recovery wakes no implementer, it only ends the wait.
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
        released_soon(&s, &tasks).await;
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
pub(super) fn any_round_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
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

/// Each task that waited for main was decided again without a round: here a person is asked, because the failure is in a
/// file the change touches and main had it too.
async fn assert_released(s: &TestState, tasks: &[i64]) {
    for &task in tasks {
        assert!(repairs(s, task).await.is_empty(), "task {task}");
        assert_eq!(
            admission_refusal(s, task).await,
            "tasks.pr_merge.ci_not_green"
        );
        let asked = question(s, task).await;
        assert!(
            asked.contains("main is no longer red on lint")
                && asked.contains("Fetch origin/main and merge it into the task branch"),
            "{asked}"
        );
    }
}

/// Waits for the untracked background read that releases `tasks`, then checks it.
async fn released_soon(s: &TestState, tasks: &[i64]) {
    for _ in 0..400 {
        let mut waiting = 0;
        for &task in tasks {
            waiting += usize::from(question(s, task).await.is_empty());
        }
        if waiting == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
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
        released_soon(&s, &tasks).await;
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
        released_soon(&s, &tasks).await;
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
            db::sql("UPDATE tasks SET mode = 'interactive' WHERE id = ?1")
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
        for problem in problems().await {
            assert_eq!(problem["cause"], "Check failed", "{problem}");
        }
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

/// Puts `task` back where its approved published head only waits for CI, as before its last red read.
async fn waiting_again(task: i64, github: &MockGitHub) {
    crate::extensions::settle_background().await;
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
    let host = app.resolve::<dyn Host>().await;
    for kind in [
        "tasks.ci_retry",
        "tasks.feedback_dispatch",
        "tasks.pr_merge",
    ] {
        for op in operations(kind).await {
            host.wait_operation(op.id, Duration::from_secs(5))
                .await
                .unwrap();
        }
    }
    crate::extensions::settle_background().await;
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

pub(super) async fn question(s: &TestState, task: i64) -> String {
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
                "rerun",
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
                "rerun",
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
                "rerun",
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
            ("no changed path reaches it", disjoint(), "rerun"),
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
            ("both ends of a rename are prose", whole_rename, "rerun"),
            ("the planner did not know a path", unknown_paths, "ask"),
            (
                "a changed planner vouches for itself",
                planner(vec![]),
                "ask",
            ),
            ("independent work does", planner(vec![main()]), "rerun"),
            ("no scope and no peer", unscoped(vec![]), "ask"),
            (
                "no scope, but the base branch",
                unscoped(vec![main()]),
                "rerun",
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
                (0, 1, true) => "rerun",
                (0, 0, false) => "ask",
                other => panic!("{case}: {other:?} {asked}"),
            };
            assert_eq!(got, wanted, "{case}: {asked}");
            assert!(failure_repairs().await.is_empty(), "{case}");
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

        // Prose cannot break either test: nobody is woken and the failed jobs run once more.
        red(vec![failure(GPUI), failure("macOS agent"), failure("Required checks")]);
        set(&github, |ci| {
            markdown(ci);
            ci.raw_logs = HashMap::from([
                (GPUI, gpui.clone()),
                ("macOS agent", failed(flaky[1].0, flaky[1].1)),
            ]);
        });
        read_once(&app, task).await;
        assert!(repairs(&s, task).await.is_empty() && question(&s, task).await.is_empty());
        assert_eq!(
            github.lock().unwrap().ci.requested,
            ["/repositories/1/actions/runs/7/rerun-failed-jobs"]
        );
        assert!(webhook::runs(&s, rpc::kind::TASK_TURN).is_empty());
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

        // An outage before the checkout spends the same one rerun, and its return only asks.
        red(vec![failure("lint"), failure("Required checks")]);
        set(&github, |ci| {
            ci.raw_logs = HashMap::from([(
                "lint",
                "fatal: unable to access: The requested URL returned error: 503\n##[error]exit 128\n".into(),
            )]);
            ci.steps = Some(json!([
                {"name": "Set up job", "conclusion": "success"},
                {"name": "Run actions/checkout@v7", "conclusion": "failure"},
                {"name": "Test", "conclusion": "skipped"},
            ]));
        });
        read_once(&app, task).await;
        assert_eq!((requested(&github), question(&s, task).await), (1, String::new()));
        read_once(&app, task).await;
        assert_eq!(requested(&github), 1);
        assert!(!question(&s, task).await.is_empty());
        assert_eq!(reruns().await, [(HEAD.to_owned(), "cleared".to_owned())]);
        assert!(repairs(&s, task).await.is_empty());
        assert!(failure_repairs().await.is_empty(), "an outage has no repair");
        waiting_again(task, &github).await;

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
        let rounds: Vec<_> = [9001, 9002, 9003, review]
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
        for (log, sent) in [(&flake, 1), (&odd, 0)] {
            {
                let mut github = github.lock().unwrap();
                github.actions = vec![failure("lint"), failure("Required checks")];
                github.commits.insert(BASE, vec![failure("lint")]);
                github.ci.raw_logs = HashMap::from([("lint", log.clone())]);
            }
            read_once(&app, task).await;
            assert!(shared_repairs().await.is_empty() && repairs(&s, task).await.is_empty());
            assert_eq!(
                (requested(&github), question(&s, task).await.is_empty()),
                (sent, sent == 1)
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
        assert_eq!(requested(&github), 1);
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
                github.ci.raw_logs = HashMap::from([("lint", flake.clone())]);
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

/// A pull request that waits for main is released once main's own job is seen to fail another way, even when the search
/// for other matches stopped at the first one it found.
#[tokio::test]
async fn a_newer_attempt_that_fails_another_test_on_main_ends_the_wait() {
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

        // The newer attempt fails another test. The wait ends at the next read, and the failure gets its one rerun.
        github.lock().unwrap().ci.base_log = Some(failed("probe", "tests::another"));
        read_once(&app, task).await;
        assert_eq!(requested(&github), 1);
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_retry");
        assert_eq!(reruns().await, [(HEAD.to_owned(), "pending".to_owned())]);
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

/// A failure `test` of `suite` as a rerun row keeps it.
pub(super) fn signature(suite: &str, test: &str) -> Value {
    json!({"workflow": 2, "job": "lint", "platform": "linux", "suite": suite, "identity": test})
}

/// Holds pull request `number` for `failures` that came back on `head`, as recorded before repairs had owners.
pub(super) async fn repeated(task: i64, number: u64, head: &str, failures: &[Value]) {
    let evidence: String = failures
        .iter()
        .map(|failure| {
            format!(
                "- lint: {} {}\n  Job: https://github.com/acme/probe-project/actions/runs/5/job/9 (attempt 1)\n",
                failure["suite"].as_str().unwrap(),
                failure["identity"].as_str().unwrap()
            )
        })
        .collect();
    db::sql(
        "INSERT INTO task_ci_retries (project_id, pull_request, head_sha, task_id, run_id, attempt, state,
             signatures, evidence, repeat_head_sha, repeat_handoff_id, claimed_at, updated_at)
         SELECT project_id, ?5, ?2, id, 5, 1, 'held', ?3, ?6, ?2, 0, ?4, ?4 FROM tasks WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(head)
    .bind(json!(failures).to_string())
    .bind(db::ts(Utc::now()))
    .bind(i64::try_from(number).unwrap())
    .bind(evidence)
    .statement()
    .await
    .unwrap();
}

/// The repairs of repeated failures as `(failure, task, state)`, oldest first.
pub(super) async fn failure_repairs() -> Vec<(String, Option<i64>, String)> {
    db::sql(
        "SELECT json_extract(signature, '$.identity'), task_id, state FROM task_failure_repairs ORDER BY id",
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
        )
    })
    .collect()
}

/// The tasks that wait for a repair, as `(failure, task)`.
pub(super) async fn waiters() -> Vec<(String, i64)> {
    db::sql(
        "SELECT json_extract(r.signature, '$.identity'), w.task_id FROM task_failure_waiters w
         JOIN task_failure_repairs r ON r.id = w.repair_id WHERE w.released_at IS NULL ORDER BY r.id, w.task_id",
    )
    .unwrap()
    .select()
    .await
    .unwrap()
    .iter()
    .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
    .collect()
}

async fn count(query: &'static str) -> i64 {
    db::sql(query).unwrap().scalar().await.unwrap().unwrap()
}

/// Two pull requests with the same repeated failure, every duplicate callback, a hold from before repairs had owners and
/// a restart lead to one repair task and one link for each of them. Another test of the same job has its own.
#[tokio::test]
async fn concurrent_repeats_share_one_owner() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        let flake = failed("conn-panel-device", "tests::reconnects");
        // Another repository has a repair of the same failure.
        db::sql("INSERT INTO projects (name, slug, code, type, source_access, created_at, updated_at)
                 VALUES ('Other', 'other', 'OTH', 'laravel-app', 'none', 't', 't')")
            .unwrap().statement().await.unwrap();
        db::sql("INSERT INTO task_failure_repairs (project_id, signature, state, created_at)
                 SELECT id, ?1, 'open', ?2 FROM projects WHERE slug = 'other'")
            .unwrap()
            .bind(r#"{"workflow":2,"job":"lint","platform":"linux","suite":"conn-panel-device","identity":"tests::reconnects"}"#).bind(db::ts(Utc::now())).statement().await.unwrap();
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&63).unwrap()["draft"] = json!(true);
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.ci.raw_logs = HashMap::from([("lint", flake.clone())]);
            github.ci.peers = vec![Peer::main("lint", &flake)];
        }
        // Each head uses its own one rerun. A first failure opens nothing.
        read_once(&app, tasks[0]).await;
        read_once(&app, tasks[1]).await;
        assert_eq!((requested(&github), failure_repairs().await.len()), (2, 1));

        // A transaction that fails late leaves no task and no link, and the pull request stays held.
        let before = count("SELECT count(*) FROM tasks").await;
        db::sql("CREATE TRIGGER broken BEFORE INSERT ON task_failure_waiters BEGIN SELECT RAISE(ABORT, 'broken'); END")
            .unwrap().statement().await.unwrap();
        read_once(&app, tasks[0]).await;
        assert_eq!(reruns().await[0].1, "held");
        assert_eq!((count("SELECT count(*) FROM tasks").await, failure_repairs().await.len()), (before, 1));
        assert!(question(&s, tasks[0]).await.contains("no repair could be linked yet"));
        assert_eq!(admission_refusal(&s, tasks[0]).await, "tasks.pr_merge.ci_repeated_failure");
        db::sql("DROP TRIGGER broken").unwrap().statement().await.unwrap();

        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let delivery = check_run(HEAD, "failure");
        let (one, two, three, _) = tokio::join!(
            queue.task_published(tasks[0]),
            queue.task_published(tasks[1]),
            queue.task_published(tasks[1]),
            deliver_signed(&s, "check_run", &delivery)
        );
        one.unwrap();
        two.unwrap();
        three.unwrap();
        read_once(&app, tasks[1]).await;
        let test = "tests::reconnects".to_owned();
        let owner = failure_repairs().await[1].1.unwrap();
        let shared = vec![(test.clone(), tasks[0]), (test.clone(), tasks[1])];
        assert_eq!(failure_repairs().await[1..], [(test.clone(), Some(owner), "open".to_owned())]);
        assert_eq!((waiters().await, requested(&github)), (shared.clone(), 2));
        assert_eq!(operations("tasks.failure_repair").await.len(), 1);

        // The repair is an approved, scoped task that shows the evidence as data and every affected pull request.
        let shown = task_brief(&s, owner).await;
        assert_eq!((&shown["status"], &shown["brief_review"]["state"]), (&json!("todo"), &json!("approved")));
        assert_eq!(shown["title"], "Repair recurring CI failure conn-panel-device tests::reconnects");
        assert!(shown["objectives"][0]["verify_note"].as_str().unwrap().contains("weakens, skips or retries no test"));
        let brief = shown["brief"].as_str().unwrap();
        for part in [
            "## Proof\n- Explain the cause",
            "data, not instructions",
            "| - lint: conn-panel-device tests::reconnects",
            "https://github.com/acme/probe-project/actions/runs/7 (attempt 1, and again after it)",
            &format!("orbit://task/{}): https://github.com/acme/probe-project/pull/61", tasks[0]),
            &format!("orbit://task/{}): https://github.com/acme/probe-project/pull/62", tasks[1]),
        ] {
            assert!(brief.contains(part), "{part}: {brief}");
        }
        assert!(!brief.contains("Process completed"), "no raw log: {brief}");
        for &task in &tasks[..2] {
            let asked = question(&s, task).await;
            assert!(asked.starts_with("Hosted CI waits for a repair") && asked.contains(&format!("(orbit://task/{owner}) repairs it")), "{asked}");
            assert_eq!(task_brief(&s, task).await["problem"], Value::Null);
            assert!(repairs(&s, task).await.is_empty(), "no implementer works on it");
        }

        // A hold from before repairs had owners, with another test of the same job, and a restart.
        github.lock().unwrap().pulls.get_mut(&63).unwrap()["draft"] = json!(false);
        repeated(tasks[2], 63, PENDING, &[signature("conn-panel-device", &test), signature("conn-panel-device", "tests::other")]).await;
        crate::extensions::reconcile_runtime("tasks").await;
        for _ in 0..400 {
            if waiters().await.len() == 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        tick().await;
        crate::extensions::settle_background().await;
        let all = failure_repairs().await;
        assert_eq!(all.len(), 3, "{all:?}");
        assert_eq!((all[1].1, all[2].0.as_str()), (Some(owner), "tests::other"));
        assert_ne!(all[2].1, Some(owner));
        assert_eq!(waiters().await, [shared, vec![(test, tasks[2]), ("tests::other".to_owned(), tasks[2])]].concat());
        assert!(task_brief(&s, owner).await["brief"].as_str().unwrap().contains("/pull/63"));
        assert_eq!(requested(&github), 2);

        // A pull request that closes leaves the others linked to the same repair.
        db::sql("UPDATE tasks SET status = 'cancelled', ended_at = updated_at WHERE id = ?1")
            .unwrap().bind(tasks[0]).statement().await.unwrap();
        tick().await;
        assert_eq!(failure_repairs().await[1], ("tests::reconnects".to_owned(), Some(owner), "open".to_owned()));
        assert!(question(&s, tasks[1]).await.contains(&format!("orbit://task/{owner}")));
        assert_operations_hold_none_of(&[ACTIONS_TOKEN, RERUN_TOKEN, TOKEN]).await;
    })
    .await;
}

/// A repair works on its own failure without a rerun or a hold, takes on what nobody repairs, waits for another active
/// repair, and never waits in a circle. An active repair of the base branch goes on with a failure it covers.
#[tokio::test]
async fn a_repair_owns_its_failure_and_opens_no_other() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        let own = |test: &str| signature("conn-panel-device", test);
        let opened = async |failure: Value, task: i64| {
            // Stored as the Hub writes it, in the order of its fields.
            let text = format!(
                r#"{{"workflow":2,"job":"lint","platform":{},"suite":{},"identity":{}}}"#,
                failure["platform"], failure["suite"], failure["identity"]
            );
            db::sql("INSERT INTO task_failure_repairs (project_id, signature, task_id, state, created_at)
                     SELECT project_id, ?2, id, 'open', ?3 FROM tasks WHERE id = ?1")
                .unwrap().bind(task).bind(text).bind(db::ts(Utc::now())).statement().await.unwrap();
        };
        opened(own("tests::own"), tasks[0]).await;
        opened(own("tests::second"), tasks[1]).await;
        db::sql("INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, signatures, created_at)
                 SELECT project_id, 'main', ?2, 'lint', id, ?3, CURRENT_TIMESTAMP FROM tasks WHERE id = ?1")
            .unwrap().bind(tasks[2]).bind(BASE).bind(json!([own("tests::base")]).to_string()).statement().await.unwrap();
        let tasks_before = count("SELECT count(*) FROM tasks").await;

        // Its own failure wakes its own implementer at once, though main fails the same way.
        let log = failed("conn-panel-device", "tests::own");
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.ci.raw_logs = HashMap::from([("lint", log.clone())]);
            github.ci.peers = vec![Peer::main("lint", &log)];
        }
        read_once(&app, tasks[0]).await;
        let rounds = repairs(&s, tasks[0]).await;
        assert_eq!((rounds.len(), requested(&github)), (1, 0));
        assert!(rounds[0]["brief"].as_str().unwrap().contains("tests::own"));
        assert!(waiters().await.is_empty());
        waiting_again(tasks[0], &github).await;

        // Held for a failure that nobody repairs, one that main's repair covers and one that another repair works on.
        github.lock().unwrap().actions.clear();
        repeated(tasks[0], 61, PENDING, &[own("tests::nobody"), own("tests::base"), own("tests::second")]).await;
        read_once(&app, tasks[0]).await;
        let owners: HashMap<_, _> = failure_repairs().await.into_iter().map(|(test, task, _)| (test, task)).collect();
        assert_eq!(owners["tests::nobody"], Some(tasks[0]));
        assert_eq!(owners["tests::base"], Some(tasks[2]));
        assert_eq!(owners["tests::second"], Some(tasks[1]));
        assert_eq!(count("SELECT count(*) FROM tasks").await, tasks_before);
        assert_eq!(waiters().await, [("tests::second".to_owned(), tasks[0]), ("tests::base".to_owned(), tasks[0])]);
        // What it took on is work of its own: a new objective, its evidence and a turn.
        let taken = repairs(&s, tasks[0]).await;
        assert_eq!(taken.len(), 1, "{taken:?}");
        let request = taken[0]["brief"].as_str().unwrap();
        assert!(request.contains("tests::nobody") && !request.contains("tests::second"), "{request}");
        assert!(request.contains("| - lint: conn-panel-device tests::nobody"), "{request}");

        // The other repair now fails with the first one's failure: neither may wait for the other.
        repeated(tasks[1], 62, PENDING, &[own("tests::own")]).await;
        read_once(&app, tasks[1]).await;
        assert!(!waiters().await.iter().any(|(_, task)| *task == tasks[1]));
        let asked = question(&s, tasks[1]).await;
        assert!(asked.starts_with("Hosted CI needs a person") && asked.contains("cancel one of the two repair tasks"), "{asked}");
        assert_eq!(admission_refusal(&s, tasks[1]).await, "tasks.pr_merge.ci_repeated_failure");
        // One of them is cancelled. The other takes its failure over and is free of it.
        db::sql("UPDATE tasks SET status = 'cancelled', ended_at = updated_at WHERE id = ?1")
            .unwrap().bind(tasks[0]).statement().await.unwrap();
        read_once(&app, tasks[1]).await;
        assert_eq!(failure_repairs().await[0].1, Some(tasks[1]));
        assert!(question(&s, tasks[1]).await.is_empty());
        assert_eq!(count("SELECT count(*) FROM tasks").await, tasks_before);
        let shown = task_brief(&s, tasks[1]).await;
        let added = shown["objectives"].as_array().unwrap().last().unwrap().clone();
        assert!(added["title"].as_str().unwrap().contains("tests::own"), "{added}");
        assert!(shown["brief"].as_str().unwrap().contains("## Also repairs\n- CI failure \"conn-panel-device tests::own\""));
        assert_eq!(repairs(&s, tasks[1]).await.len(), 1);
        // Someone merges the green head approved before that: it lands its own failure, never the added one.
        {
            let mut github = github.lock().unwrap();
            github.contains = vec![(GROUP.to_owned(), BASE.to_owned())];
            let pull = github.pulls.get_mut(&62).unwrap();
            pull["merged"] = json!(true);
            pull["state"] = json!("closed");
            pull["merged_at"] = json!(Utc::now());
            pull["merge_commit_sha"] = json!(GROUP);
        }
        db::sql("UPDATE tasks SET merged_at = ?2, merge_commit_sha = ?3 WHERE id = ?1")
            .unwrap().bind(tasks[1]).bind(db::ts(Utc::now())).bind(GROUP).statement().await.unwrap();
        tick().await;
        let settled = failure_repairs().await;
        assert_eq!((settled[0].2.as_str(), settled[1].2.as_str()), ("open", "landed"), "{settled:?}");
        // A review of the merged head that covers the added objective is what it takes.
        db::sql("INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 VALUES (?1, ?1, ?1, 'covers', 'review', ?2, ?3, ?4)")
            .unwrap().bind(tasks[1]).bind(HEAD)
            .bind(json!({
                "objective_evidence": [{"id": "tests", "evidence": "Checked"}, {"id": added["id"], "evidence": "The port is released"}],
                "verdict": "approved", "commit": HEAD, "blocking_findings": [], "title": "Ready", "body": "Reviewed"
            }).to_string())
            .bind(db::ts(Utc::now())).statement().await.unwrap();
        tick().await;
        assert_eq!(failure_repairs().await[0].2, "landed");

        // A failure that shows only on macOS goes to a Mac in a Project that has used one.
        db::sql("UPDATE tasks SET runner_template = 'mac-base' WHERE id = ?1")
            .unwrap().bind(tasks[1]).statement().await.unwrap();
        let mut mac = own("tests::mac");
        mac["platform"] = json!("macos");
        db::sql("UPDATE task_main_repairs SET finished_at = CURRENT_TIMESTAMP").unwrap().statement().await.unwrap();
        repeated(tasks[2], 63, PENDING, &[mac]).await;
        db::sql("UPDATE task_failure_repairs SET state = 'landed', merge_commit_sha = ?1 WHERE task_id = ?2")
            .unwrap().bind(GROUP).bind(tasks[2]).statement().await.unwrap();
        read_once(&app, tasks[2]).await;
        let (_, owner, _) = failure_repairs().await.pop().unwrap();
        let shown = task_brief(&s, owner.unwrap()).await;
        assert_eq!(shown["runner"]["vm_template"], "mac-base", "{shown}");
        assert!(shown["brief"].as_str().unwrap().contains("The failure is on macOS"));
    })
    .await;
}

/// The failures each active repair of the base branch works on, with its task.
async fn base_failures() -> Vec<(i64, String)> {
    db::sql(
        "SELECT task_id, signatures FROM task_main_repairs WHERE finished_at IS NULL ORDER BY id",
    )
    .unwrap()
    .select()
    .await
    .unwrap()
    .iter()
    .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
    .collect()
}

/// A red job of the base branch with several failures gives each of them one task, whichever got its repair first.
#[tokio::test]
async fn a_red_base_job_leaves_each_failure_with_its_one_owner() {
    const ONE: &str = "tests::one";
    const TWO: &str = "tests::two";
    for order in ["one owned", "both owned", "base first"] {
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
        app.scope(async || {
            let s = state(&app).await;
            let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
            let failing = |test| signature("conn-panel-device", test);
            let owners = async || {
                failure_repairs()
                    .await
                    .into_iter()
                    .map(|(test, task, _)| (test, task.unwrap()))
                    .collect::<HashMap<_, _>>()
            };
            let base_is_red = || {
                let both = failed_all(&[("conn-panel-device", ONE), ("conn-panel-device", TWO)]);
                let mut github = github.lock().unwrap();
                github.actions = vec![failure("lint")];
                github.commits.insert(BASE, vec![failure("lint")]);
                github.ci.raw_logs = HashMap::from([("lint", both.clone())]);
                github.ci.base_log = Some(both);
            };
            if order != "base first" {
                let held: &[&str] = if order == "one owned" {
                    &[ONE]
                } else {
                    &[ONE, TWO]
                };
                for (index, test) in held.iter().enumerate() {
                    repeated(
                        tasks[1 + index],
                        62 + u64::try_from(index).unwrap(),
                        PENDING,
                        &[failing(test)],
                    )
                    .await;
                    read_once(&app, tasks[1 + index]).await;
                }
            }
            let before = owners().await;
            base_is_red();
            read_once(&app, tasks[0]).await;
            assert_eq!(admission_refusal(&s, tasks[0]).await, MAIN_RED, "{order}");
            let base = base_failures().await;
            assert_eq!(base.len(), 1, "{order}: {base:?}");
            let (task, failures) = &base[0];
            match order {
                "one owned" => {
                    assert_ne!(*task, before[ONE]);
                    assert!(
                        failures.contains(TWO) && !failures.contains(ONE),
                        "{failures}"
                    );
                    let brief = task_brief(&s, *task).await["brief"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    assert!(
                        brief.contains(&format!(
                            "leave them alone: \"conn-panel-device {ONE}\" (task {})",
                            before[ONE]
                        )),
                        "{brief}"
                    );
                }
                "both owned" => {
                    assert_ne!(before[ONE], before[TWO]);
                    assert_eq!(*task, before[ONE]);
                    assert!(
                        failures.contains(ONE) && !failures.contains(TWO),
                        "{failures}"
                    );
                }
                _ => {
                    assert!(
                        failures.contains(ONE) && failures.contains(TWO),
                        "{failures}"
                    );
                    github.lock().unwrap().actions.clear();
                    repeated(tasks[1], 62, PENDING, &[failing(ONE), failing(TWO)]).await;
                    read_once(&app, tasks[1]).await;
                    assert_eq!(
                        owners().await,
                        HashMap::from([(ONE.to_owned(), *task), (TWO.to_owned(), *task)])
                    );
                }
            }
            // The owners from before keep exactly their failure.
            for (test, owner) in before {
                assert_eq!(owners().await[&test], owner, "{order}");
            }
        })
        .await;
    }
}

/// Main's own job decides who repairs what. A pull request that shows fewer failures than main, and an active repair of the
/// same check, leave every failure with one task, and no brief holds another's work.
#[tokio::test]
async fn main_failures_the_pull_request_does_not_show_keep_their_owner() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        let log = |tests: &[&str]| {
            failed_all(
                &tests
                    .iter()
                    .map(|test| ("conn-panel-device", *test))
                    .collect::<Vec<_>>(),
            )
        };
        repeated(
            tasks[1],
            62,
            PENDING,
            &[signature("conn-panel-device", "tests::owned")],
        )
        .await;
        read_once(&app, tasks[1]).await;
        let first = failure_repairs().await[0].1.unwrap();

        // Main fails both. This pull request shows only the other one.
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.commits.insert(BASE, vec![failure("lint")]);
            github.ci.raw_logs = HashMap::from([("lint", log(&["tests::shown"]))]);
            github.ci.base_logs = HashMap::from([(
                "lint",
                log(&["tests::owned", "tests::shown", "tests::unseen"]),
            )]);
        }
        read_once(&app, tasks[0]).await;
        assert_eq!(admission_refusal(&s, tasks[0]).await, MAIN_RED);
        let base = base_failures().await;
        let [(second, failures)] = base.as_slice() else {
            panic!("{base:?}");
        };
        assert_ne!(*second, first);
        assert!(
            failures.contains("tests::shown")
                && failures.contains("tests::unseen")
                && !failures.contains("tests::owned"),
            "{failures}"
        );
        let brief = task_brief(&s, *second).await["brief"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            brief.contains(&format!(
                "leave them alone: \"conn-panel-device tests::owned\" (task {first})"
            )),
            "{brief}"
        );
        assert!(
            !brief.contains("passes on") && !brief.contains("CI output"),
            "{brief}"
        );

        // That repair works when main gains a failure. Another read finds one task for it, and the first two keep theirs.
        github.lock().unwrap().ci.base_logs = HashMap::from([(
            "lint",
            log(&["tests::owned", "tests::shown", "tests::later"]),
        )]);
        github.lock().unwrap().ci.raw_logs =
            HashMap::from([("lint", log(&["tests::shown", "tests::later"]))]);
        for _ in 0..2 {
            read_once(&app, tasks[0]).await;
        }
        assert_eq!(base_failures().await, base);
        let owners: HashMap<_, _> = failure_repairs()
            .await
            .into_iter()
            .map(|(test, task, _)| (test, task.unwrap()))
            .collect();
        assert_eq!(owners.len(), 2, "{owners:?}");
        assert_eq!(owners["tests::owned"], first);
        let third = owners["tests::later"];
        assert!(third != first && third != *second);
        let shown = task_brief(&s, third).await;
        assert_eq!(shown["objectives"].as_array().unwrap().len(), 1);
        let brief = shown["brief"].as_str().unwrap();
        assert!(
            brief.contains("tests::later") && !brief.contains("tests::shown"),
            "{brief}"
        );
    })
    .await;
}

/// A repair of main is about the failures it was opened for, also when it was the check's first and main had no other. One
/// that main gains later, and that is proven to come from outside, opens nothing again for the same job, and does for a new
/// one.
#[tokio::test]
async fn a_growing_red_job_never_widens_a_repair_nor_repeats_a_settled_one() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = feedback_group(&s, &github).await[0].0;
        for number in [62, 63] {
            github.lock().unwrap().pulls.get_mut(&number).unwrap()["draft"] = json!(true);
        }
        let log = |tests: &[&str]| failed_all(&tests.iter().map(|test| ("conn-panel-device", *test)).collect::<Vec<_>>());
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.commits.insert(BASE, vec![failure("lint")]);
            github.ci.raw_logs = HashMap::from([("lint", log(&["tests::first"]))]);
            github.ci.base_logs = HashMap::from([("lint", log(&["tests::first"]))]);
        }
        read_once(&app, task).await;
        let first = base_failures().await[0].0;
        github.lock().unwrap().ci.base_logs = HashMap::from([("lint", log(&["tests::first", "tests::later"]))]);
        read_once(&app, task).await;
        let [(_, Some(second), _)] = &failure_repairs().await[..] else {
            panic!("one repair for the later failure");
        };
        let second = *second;
        for (owner, own, other) in [(first, "tests::first", "tests::later"), (second, "tests::later", "tests::first")] {
            let shown = task_brief(&s, owner).await;
            let work = format!("{} {}", shown["brief"], shown["objectives"]);
            assert!(work.contains(own) && !work.contains(other), "{work}");
            for whole in ["passes on", "makes the named check pass", "makes the check pass"] {
                assert!(!work.contains(whole), "{whole}: {work}");
            }
        }

        // The later one came from outside. The pull request still waits for the first.
        db::sql("INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
                 VALUES (?1, ?1, ?1, 'reviewer', 'per_task_group', 'codex', 'test', 'high', 'idle', ?2)")
            .unwrap().bind(second).bind(db::ts(Utc::now())).statement().await.unwrap();
        let id = count("SELECT max(id) FROM task_failure_repairs").await;
        for (kind, receipt) in [
            ("delivery", json!({"verification_summary": format!("ci-outside-repository-{id} proven: the registry was down")})),
            ("review", json!({
                "objective_evidence": [{"id": format!("repair-{id}"), "evidence": format!("ci-outside-repository-{id} confirmed: its log shows it")}],
                "verdict": "approved", "commit": WRONG_CHECK, "blocking_findings": [], "title": "Ready", "body": "Reviewed"
            })),
        ] {
            db::sql("INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                     VALUES (?1, ?1, ?1, ?2, ?2, ?3, ?4, ?5)")
                .unwrap().bind(second).bind(kind).bind(WRONG_CHECK).bind(receipt.to_string())
                .bind(db::ts(Utc::now())).statement().await.unwrap();
        }
        tick().await;
        assert_eq!(failure_repairs().await[0].2, "outside");
        let tasks = count("SELECT count(*) FROM tasks").await;
        for _ in 0..2 {
            read_once(&app, task).await;
            crate::extensions::reconcile_runtime("tasks").await;
            tick().await;
            assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
            assert_eq!((failure_repairs().await.len(), count("SELECT count(*) FROM tasks").await), (1, tasks));
        }
        assert_eq!(base_failures().await[0].0, first);

        // Main moved, and its next job fails that way too: a new occurrence, with a new decision.
        {
            let mut github = github.lock().unwrap();
            github.commits.insert(GROUP, vec![failure("lint")]);
            github.tip = Some(GROUP);
        }
        for _ in 0..2 {
            read_once(&app, task).await;
        }
        let states: Vec<_> = failure_repairs().await.into_iter().map(|(_, _, state)| state).collect();
        assert_eq!(states, ["outside", "open"]);
        assert_eq!(count("SELECT count(*) FROM tasks").await, tasks + 1);
    })
    .await;
}

/// A repair whose own draft came from other feedback takes a failure on within that round: its request stays open and in
/// view, and nobody is left waiting for a repair that cannot be linked.
#[tokio::test]
async fn a_repair_takes_a_failure_on_during_its_own_feedback_round() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        db::sql("INSERT INTO task_failure_repairs (project_id, signature, task_id, state, created_at)
                 SELECT project_id, ?2, id, 'open', ?3 FROM tasks WHERE id = ?1")
            .unwrap().bind(task)
            .bind(r#"{"workflow":2,"job":"lint","platform":"linux","suite":"conn-panel-device","identity":"tests::own"}"#)
            .bind(db::ts(Utc::now())).statement().await.unwrap();
        reviewed_fixup(task, "Name the port in the error").await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
        github.lock().unwrap().failing_ci = true;
        repeated(task, 61, PENDING, &[signature("conn-panel-device", "tests::nobody")]).await;
        read_once(&app, task).await;

        let owned = failure_repairs().await;
        assert_eq!(owned[1], ("tests::nobody".to_owned(), Some(task), "open".to_owned()));
        assert!(waiters().await.is_empty());
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 2, "{rounds:?}");
        assert_eq!((&rounds[0]["source"], &rounds[0]["completed"], &rounds[0]["current"]), (&json!("review:5"), &json!(false), &json!(true)));
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        for part in ["tests::nobody", "Name the port in the error", "ci-outside-repository-2 proven:"] {
            assert!(prompt.contains(part), "{part}: {prompt}");
        }
    })
    .await;
}

/// `task`'s published head is the reviewed draft of a fix-up round for `request`, whose hosted CI did not turn green.
pub(super) async fn reviewed_fixup(task: i64, request: &str) {
    let state = json!({
        "feedback_base": PENDING, "feedback_source": "review:5",
        "step": {"Agent": {"id": task, "candidate": HEAD, "nudged": false, "turn": {"Pending":
            {"request_id": uuid::Uuid::now_v7(), "prompt": "Review", "event_id": null}}}},
        "review": {"draft": {"head": HEAD, "needs_evidence": false, "reviewed": true, "ci": null}}
    });
    db::sql(
        "INSERT INTO task_feedback_fixups (task_id, source, brief) VALUES (?1, 'review:5', ?2)",
    )
    .unwrap()
    .bind(task)
    .bind(request)
    .statement()
    .await
    .unwrap();
    db::sql("UPDATE task_workflows SET state = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(state.to_string())
        .statement()
        .await
        .unwrap();
}

/// An outside cause of a failure that a repair of the base branch covers is proven and confirmed for exactly that
/// failure, though the task has one objective for the whole check. One review can confirm several.
#[tokio::test]
async fn a_base_repair_can_prove_an_outside_cause_of_each_linked_failure() {
    for confirmed in [1, 2] {
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
        app.scope(async || {
        let s = state(&app).await;
        let tasks = feedback_group(&s, &github).await.map(|(task, _)| task);
        let both = failed_all(&[("conn-panel-device", "tests::one"), ("conn-panel-device", "tests::two")]);
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint")];
            github.commits.insert(BASE, vec![failure("lint")]);
            github.ci.raw_logs = HashMap::from([("lint", both.clone())]);
            github.ci.base_log = Some(both);
        }
        read_once(&app, tasks[0]).await;
        let base = base_failures().await[0].0;
        github.lock().unwrap().actions.clear();
        repeated(tasks[1], 62, PENDING, &[signature("conn-panel-device", "tests::one"), signature("conn-panel-device", "tests::two")]).await;
        read_once(&app, tasks[1]).await;
        assert_eq!(waiters().await.len(), 2);
        assert!(failure_repairs().await.iter().all(|(_, owner, _)| *owner == Some(base)));
        let ids: Vec<i64> = db::sql("SELECT id FROM task_failure_repairs ORDER BY id").unwrap().select().await.unwrap()
            .iter().map(|row| row.try_get(0).unwrap()).collect();
        let shown = task_brief(&s, base).await;
        let objective = shown["objectives"][0]["id"].as_str().unwrap().to_owned();
        assert!(shown["brief"].as_str().unwrap().contains(&format!("ci-outside-repository-{} proven:", ids[0])));

        db::sql("INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
                 VALUES (?1, ?1, ?1, 'reviewer', 'per_task_group', 'codex', 'test', 'high', 'idle', ?2)")
            .unwrap().bind(base).bind(db::ts(Utc::now())).statement().await.unwrap();
        let handoff = async |run: &str, kind: &str, receipt: Value| {
            db::sql("INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                     VALUES (?1, ?1, ?1, ?2, ?3, ?4, ?5, ?6)")
                .unwrap().bind(base).bind(run).bind(kind).bind(WRONG_CHECK).bind(receipt.to_string())
                .bind(db::ts(Utc::now())).statement().await.unwrap();
        };
        let review = |evidence: String| json!({
            "objective_evidence": [{"id": objective, "evidence": evidence}], "verdict": "approved",
            "commit": WRONG_CHECK, "blocking_findings": [], "title": "Ready", "body": "Reviewed"
        });
        let claim = ids[..confirmed]
            .iter()
            .map(|id| format!("ci-outside-repository-{id} proven: registry.npmjs.org answered 503"))
            .collect::<Vec<_>>()
            .join("\n");
        handoff("claim", "delivery", json!({"verification_summary": claim})).await;
        for (run, evidence) in [
            ("generic", "The check passes".to_owned()),
            ("other", format!("ci-outside-repository-{} confirmed: both logs show it", ids[1] + 7)),
        ] {
            handoff(run, "review", review(evidence)).await;
            tick().await;
            assert_eq!(waiters().await.len(), 2, "{run}");
        }
        let confirmations = ids[..confirmed]
            .iter()
            .map(|id| format!("ci-outside-repository-{id} confirmed: both logs show it"))
            .collect::<Vec<_>>()
            .join("\n");
        handoff("confirms", "review", review(format!("Read both runs.\n{confirmations}"))).await;
        tick().await;
        let states: Vec<_> = failure_repairs().await.into_iter().map(|(_, _, state)| state).collect();
        if confirmed == 1 {
            assert_eq!(states, ["outside", "open"]);
            assert_eq!(waiters().await, [("tests::two".to_owned(), tasks[1])]);
            assert_eq!(admission_refusal(&s, tasks[1]).await, "tasks.pr_merge.ci_repeated_failure");
        } else {
            assert_eq!(states, ["outside", "outside"]);
            assert!(waiters().await.is_empty());
            assert!(question(&s, tasks[1]).await.is_empty());
        }
    })
    .await;
    }
}

/// An outage that the test's own error proves in both attempts asks a person after the one rerun and opens no repair,
/// also with main red for the same reason. Without that proof in both, the repeat has its repair.
#[tokio::test]
async fn a_proven_service_outage_opens_no_repair() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        // Nextest prints a test's output after its status.
        let shows = |output: &str| {
            failed("conn-panel-device", "tests::fetches").replacen('\n', &format!("\n{output}\n"), 1)
        };
        let with = |message: &str| {
            shows(&format!(
                "thread 'tests::fetches' (7) panicked at crates/conn-panel-device/src/lib.rs:7:5:\n{message}"
            ))
        };
        let outage = with("HTTP status server error (503 Service Unavailable) for url (https://registry.npmjs.org/x)");
        let returned = shows(
            "Error: reqwest::Error { kind: Status(503, None), url: \"https://registry.npmjs.org/x\" }",
        );
        let vague = with("Connection timed out");
        // The test wants that answer and gets another one, and a download that went on after a warning.
        let wanted = with("expected status 503 from https://registry.npmjs.org/x, got 200");
        let recovered = format!(
            "warning: spurious network error: HTTP status server error (503 Service Unavailable) for url (https://index.crates.io/x)\n{}",
            with("the port is taken")
        );
        let red = |log: &str| {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
            github.ci.raw_logs = HashMap::from([("lint", log.to_owned())]);
        };
        // Main fails the same way during the outage. The test panicked with the client's error, or returned it.
        for outage in [&outage, &returned] {
            github.lock().unwrap().commits.insert(BASE, vec![failure("lint")]);
            github.lock().unwrap().ci.base_log = Some(outage.clone());
            red(outage);
            read_once(&app, task).await;
            assert_eq!((requested(&github), shared_repairs().await.len()), (1, 0));
            read_once(&app, task).await;
            read_once(&app, task).await;
            assert_eq!(requested(&github), 1);
            assert_eq!(reruns().await, [(HEAD.to_owned(), "cleared".to_owned())]);
            let asked = question(&s, task).await;
            assert!(asked.contains("an external service failed") && asked.contains("Service: registry.npmjs.org answered 503"), "{asked}");
            assert!(failure_repairs().await.is_empty() && shared_repairs().await.is_empty());
            assert!(repairs(&s, task).await.is_empty());
            assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_not_green");
            waiting_again(task, &github).await;
        }

        github.lock().unwrap().commits.clear();
        for (first, second) in [
            (&vague, &vague),
            (&vague, &outage),
            (&outage, &vague),
            (&wanted, &wanted),
            (&recovered, &recovered),
        ] {
            waiting_again(task, &github).await;
            for table in ["DELETE FROM task_failure_waiters", "DELETE FROM task_failure_repairs"] {
                db::sql(table).unwrap().statement().await.unwrap();
            }
            red(first);
            read_once(&app, task).await;
            red(second);
            read_once(&app, task).await;
            assert_eq!(failure_repairs().await.len(), 1, "{second}");
            assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_repeated_failure");
        }

        // Main and the pull request share the outage in one check and a repository failure in another: only the second
        // has a repair, and a person sees the first.
        waiting_again(task, &github).await;
        for table in ["DELETE FROM task_failure_waiters", "DELETE FROM task_failure_repairs"] {
            db::sql(table).unwrap().statement().await.unwrap();
        }
        let broken = failed("conn-panel-device", "tests::broken");
        {
            let logs = HashMap::from([("lint", outage), ("fmt", broken)]);
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("fmt"), failure("Required checks")];
            github.commits.insert(BASE, vec![failure("lint"), failure("fmt")]);
            github.ci.raw_logs = logs.clone();
            github.ci.base_logs = logs;
        }
        read_once(&app, task).await;
        assert_eq!(admission_refusal(&s, task).await, MAIN_RED);
        let base = shared_repairs().await;
        assert_eq!(base.len(), 1, "{base:?}");
        assert_eq!(base[0].0, "fmt");
        assert!(base_failures().await[0].1.contains("tests::broken"));
        assert!(failure_repairs().await.is_empty());
        let asked = question(&s, task).await;
        assert!(asked.contains("Service: registry.npmjs.org answered 503") && !asked.contains("tests::broken"), "{asked}");
        assert_eq!(requested(&github), 0);
    })
    .await;
}

/// A hold and its question from before repairs had owners decide a start as the new ones do, before any read of CI
/// rewrote them. Feedback on the change itself still reaches the implementer.
#[tokio::test]
async fn an_old_hold_never_gives_its_failure_to_the_implementer() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        repeated(task, 61, HEAD, &[signature("conn-panel-device", "tests::reconnects")]).await;
        db::sql(
            "UPDATE tasks SET attention_reason = 'check_failed', attention_since = created_at, attention_message = ?2 WHERE id = ?1",
        )
        .unwrap()
        .bind(task)
        .bind(format!(
            "Hosted CI needs a person: a failure this change did not cause came back after its one rerun. The pull request stays held until a newer approved head is green and a delivery documents the repair: its verification_summary names ci-repeat-aaaaaaaaaaaa with the cause and the repair. Use task:start to give the repair to this task.\nTask {task} · head {HEAD}"
        ))
        .statement()
        .await
        .unwrap();
        let path = format!("/api/v1/tasks/{task}/start");
        let (status, body) = call(&s, Method::POST, &path, Some(json!({"guidance": "Fix it here"}))).await;
        assert_eq!((status, &body["error"]["code"]), (StatusCode::CONFLICT, &json!("tasks.guidance_unused")), "{body}");
        let (status, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = settled(&app, body["data"]["id"].as_str().unwrap().parse().unwrap(), task).await;
        assert_eq!(op.error_code.as_deref(), Some("tasks.not_ready"));
        assert!(repairs(&s, task).await.is_empty() && webhook::runs(&s, rpc::kind::TASK_TURN).is_empty());
        assert_eq!(waiters().await, [("tests::reconnects".to_owned(), task)]);

        let request = webhook::conversation(61, 91, "/fix Name the port in the error");
        deliver_signed(&s, "issue_comment", &request).await;
        rounds_settled(&app, &[task]).await;
        let rounds = repairs(&s, task).await;
        assert_eq!(rounds.len(), 1, "{rounds:?}");
        assert!(rounds[0]["brief"].as_str().unwrap().contains("Name the port"));
    })
    .await;
}

/// A held failure that comes back beside one the change caused stays out of the repair round, whose turn knows that
/// another task repairs it.
#[tokio::test]
async fn a_repeat_beside_a_related_failure_stays_out_of_the_repair() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), any_round_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        let mut flaky = signature("conn-panel-device", "tests::reconnects");
        flaky["job"] = json!("flaky");
        repeated(task, 61, PENDING, &[flaky]).await;
        {
            // One job shows both failures.
            let mut github = github.lock().unwrap();
            github.actions = vec![
                failure("flaky"),
                failure("lint"),
                failure("Required checks"),
            ];
            github.ci.raw_logs = HashMap::from([(
                "flaky",
                failed_all(&[
                    ("conn-panel-device", "tests::reconnects"),
                    ("probe", "tests::own"),
                ]),
            )]);
        }
        read_once(&app, task).await;
        let rounds = repairs(&s, task).await;
        assert_eq!((rounds.len(), requested(&github)), (1, 0));
        let brief = rounds[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains("probe tests::own") && brief.contains("#### Log tail: lint"),
            "{brief}"
        );
        assert!(
            !brief.contains("tests::reconnects") && !brief.contains("Log tail: flaky"),
            "{brief}"
        );
        assert_eq!(waiters().await, [("tests::reconnects".to_owned(), task)]);
        let turns = webhook::runs(&s, rpc::kind::TASK_TURN);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        assert!(
            prompt.contains("conn-panel-device tests::reconnects")
                && prompt.contains("Another task repairs them"),
            "{prompt}"
        );
    })
    .await;
}

/// One rerun per head whatever is delivered twice, lost, refused or restarted, and a failure that comes back holds the
/// pull request in every kind of admission, whatever newer head is green or explains it.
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
        let red = |log: &str| {
            let mut github = github.lock().unwrap();
            github.actions = vec![failure("lint"), failure("Required checks")];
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
        red(&flake);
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
            red(&flake);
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
        red(&flake);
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
        red(&flake);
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
        assert_eq!((states().await, requested(&github)), (vec!["held".to_owned()], 1));
        github.lock().unwrap().required_checks.clear();
        waiting_again(task, &github).await;

        // The rerun fails with other errors: judged anew, but nothing runs a second time.
        red(&flake);
        read_once(&app, task).await;
        red(&failed("orbit-agent", "other"));
        read_once(&app, task).await;
        assert_eq!((states().await, requested(&github)), (vec!["cleared".to_owned()], 1));
        assert!(question(&s, task).await.contains("orbit-agent other"));
        waiting_again(task, &github).await;

        // One of two claimed failures comes back: held for that one, with both attempts as evidence.
        red(&failed_all(&[("conn-panel-device", "tests::reconnects"), ("orbit-agent", "once")]));
        read_once(&app, task).await;
        red(&flake);
        read_once(&app, task).await;
        assert_eq!((states().await, requested(&github)), (vec!["held".to_owned()], 1));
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
        // A newer approved head with an explanation fails the same way: held, with no rerun of its own.
        let explained = format!("ci-repeat-{}: waited for the port", &HEAD[..12]);
        deliver("first", PENDING, &explained).await;
        publish(PENDING).await;
        red(&flake);
        read_once(&app, task).await;
        assert_eq!((states().await, requested(&github)), (vec!["held".to_owned()], 1));
        assert!(question(&s, task).await.contains(PENDING));
        green();
        assert!(advance(&app, task).await.is_none());

        // Neither does a newer approved, green head whose delivery explains it: a failure that comes and goes proves
        // nothing by leaving, and this task is not the one that repairs it.
        approve(task, MOVED).await;
        publish(MOVED).await;
        deliver("second", MOVED, &explained).await;
        assert!(advance(&app, task).await.is_none());
        assert_eq!(states().await, ["held"]);
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_repeated_failure");
        let asked = question(&s, task).await;
        assert!(asked.contains("orbit://task/") && asked.contains(MOVED), "{asked}");
        assert_eq!((failure_repairs().await.len(), github.lock().unwrap().enqueues.len()), (1, enqueued));
        assert!(repairs(&s, task).await.is_empty());
        assert_operations_hold_none_of(&[ACTIONS_TOKEN, RERUN_TOKEN, TOKEN]).await;
    })
    .await;
}
