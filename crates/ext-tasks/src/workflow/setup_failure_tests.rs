//! A setup failure the node's structured `monorepo/task-check.sh` report declares waits in its check for the Hub to
//! run it again, without a repair turn, at most `SETUP_FAILURE_RECOVERY_LIMIT` times per delivery; then the task flags
//! `check_failed`. A raw exit status 2 without a valid report stays an ordinary check failure that spends a repair
//! attempt.

use laravel::Application;
use orbit_proto::instance_check::CheckReport;

use super::review_guard_tests::{deliver, flagged, group_task, sha};
use super::tests::app;
use super::*;

/// The bounded, redacted report a node sends for a setup failure, read from what the script wrote.
fn setup_report() -> CheckReport {
    let raw = json!({
        "head": sha(1).as_str(),
        "status": "setup_failure",
        "exit_code": 2,
        "failures": {"check": 0, "setup": 1},
        "steps": [{"group": "task-check", "step": "setup", "result": "failed", "failure": "setup",
                   "message": "cannot start cargo: GITHUB_TOKEN=ghp_secret"}],
    });
    CheckReport::parse(&serde_json::to_vec(&raw).unwrap(), 2).expect("a valid report")
}

fn setup_failure() -> Checked {
    Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 2,
        output: "task-check: cannot start cargo: GITHUB_TOKEN=ghp_secret".into(),
        report: Some(setup_report()),
    }
}

fn failure(exit_code: i64, output: &str) -> Checked {
    Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code,
        output: output.into(),
        report: None,
    }
}

/// Settles the pending check under a new Operation as `check_finished` does inside its transaction.
pub(super) async fn settle(task: i64, checked: Checked) -> Option<Refusal> {
    let run = task_checks::Run {
        kind: task_checks::Kind::Command,
        project: true,
        refusal: None,
    };
    settle_as(task, run, checked).await
}

/// [`settle`] of what `run` ordered.
pub(super) async fn settle_as(
    task: i64,
    run: task_checks::Run,
    checked: Checked,
) -> Option<Refusal> {
    record_check(task, Uuid::new_v4()).await.unwrap();
    let pending = pending_check(task).await.unwrap().expect("a pending check");
    Box::pin(tasks::transaction(Box::pin(settle_and_record(
        task,
        pending.handoff_id,
        pending.commit,
        run,
        Ok(checked),
    ))))
    .await
    .unwrap()
    .0
}

async fn saved(task: i64) -> Workflow {
    store::workflow(task).await.unwrap().unwrap()
}

/// The task's kept checks: status, exit code, failure class, report and summary, oldest first.
async fn kept(task: i64) -> Vec<(String, Option<i64>, Option<String>, Option<String>, String)> {
    tasks_store::sql(
        "SELECT status, exit_code, failure, report, safe_summary FROM task_checks WHERE task_id = ?1 ORDER BY id",
    )
    .unwrap()
    .bind(task)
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
            row.try_get(4).unwrap(),
        )
    })
    .collect()
}

#[laravel::test(app = app)]
async fn setup_failure_routes_to_recovery_without_spending_repair_budget(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    let handoff = pending_check(group.id).await.unwrap().unwrap().handoff_id;

    let refusal = settle(group.id, setup_failure()).await.expect("a failure");
    assert_eq!(refusal.code, "tasks.check_failed");
    let workflow = saved(group.id).await;
    assert!(
        matches!(workflow.step, Step::Checking { handoff: h, operation: None, .. } if h == handoff),
        "the delivery waits in its check: {:?}",
        workflow.step
    );
    assert_eq!(workflow.check_failures, 0, "no repair attempt is spent");
    assert_eq!(workflow.last_failed_check_commit, None);
    assert_eq!(
        workflow.setup_recoveries,
        Some(SetupRecoveries { handoff, count: 1 })
    );
    assert!(flagged(group.id).await.is_none());
    assert!(
        setup_recovery_attempt(group.id, handoff)
            .await
            .unwrap()
            .is_some()
    );

    // The check runs again on the same delivery and passes: the reviewer is next, with the repair budget whole.
    assert!(settle(group.id, failure(0, "ok")).await.is_none());
    let workflow = saved(group.id).await;
    assert!(
        matches!(workflow.step, Step::Agent(_)),
        "{:?}",
        workflow.step
    );
    assert_eq!(workflow.check_failures, 0);
}

#[laravel::test(app = app)]
async fn setup_failure_records_bounded_redacted_observation(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    settle(group.id, setup_failure()).await.expect("a failure");

    let rows = kept(group.id).await;
    let [(status, exit_code, failure, report, summary)] = rows.as_slice() else {
        panic!("one kept check: {rows:?}");
    };
    assert_eq!(
        (status.as_str(), *exit_code, failure.as_deref()),
        ("failed", Some(2), Some("setup"))
    );
    assert_eq!(
        summary,
        "The Project check could not set up: exit code 2, 1 setup and 0 check failures."
    );
    let report = report.as_deref().expect("the report is kept");
    assert!(
        !report.contains("ghp_secret") && !report.contains("cannot start cargo"),
        "{report}"
    );
    assert!(!summary.contains("ghp_secret"));
    let kept: CheckReport = serde_json::from_str(report).unwrap();
    assert_eq!(kept, setup_report());
}

#[laravel::test(app = app)]
async fn setup_failure_recovery_cap_flags_attention(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    let handoff = pending_check(group.id).await.unwrap().unwrap().handoff_id;
    for n in 1..=SETUP_FAILURE_RECOVERY_LIMIT {
        settle(group.id, setup_failure()).await.expect("a failure");
        assert!(flagged(group.id).await.is_none(), "recovery {n}");
        assert!(
            setup_recovery_attempt(group.id, handoff)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            setup_recovery_attempt(group.id, handoff).await.unwrap(),
            Some(n),
            "recovery {n} is the attempt that waits"
        );
    }
    let refusal = settle(group.id, setup_failure()).await.expect("a failure");
    assert_eq!(refusal.code, "tasks.check_failed");
    let (reason, message) = flagged(group.id).await.expect("flagged after the cap");
    assert_eq!(reason, "check_failed");
    assert!(message.contains("could not set up"), "{message}");
    assert!(message.contains("3 times in a row"), "{message}");
    assert!(!message.contains("ghp_secret"));
    assert_eq!(
        setup_recovery_attempt(group.id, handoff).await.unwrap(),
        None
    );
    assert_eq!(
        setup_recovery_attempt(group.id, handoff).await.unwrap(),
        None,
        "a flagged task waits for no recovery"
    );
    let workflow = saved(group.id).await;
    assert_eq!(
        workflow.check_failures, 0,
        "still no repair attempt is spent"
    );
    assert!(matches!(
        workflow.step,
        Step::Checking {
            operation: None,
            ..
        }
    ));
    assert_eq!(kept(group.id).await.len(), 3);
}

#[laravel::test(app = app)]
async fn setup_failure_raw_exit_2_without_report_stays_check_failure(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    // `pytest` and `grep` exit 2 too: without a valid report that is a failed check the implementer repairs.
    settle(group.id, failure(2, "ERROR: usage"))
        .await
        .expect("a failure");
    let workflow = saved(group.id).await;
    assert_eq!(workflow.check_failures, 1, "a repair attempt is spent");
    assert_eq!(workflow.setup_recoveries, None);
    assert!(matches!(workflow.step, Step::Agent(_)));

    // A report that disagrees with the exit status is no setup failure either.
    deliver(group.id, "deliver-2", &sha(2)).await;
    let mut lying = setup_report();
    lying.exit_code = 1;
    let result = Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 2,
        output: String::new(),
        report: Some(lying),
    };
    settle(group.id, result).await.expect("a failure");
    assert_eq!(saved(group.id).await.check_failures, 2);
    let failures: Vec<_> = kept(group.id)
        .await
        .into_iter()
        .map(|(_, code, failure, _, summary)| (code, failure, summary))
        .collect();
    assert_eq!(
        failures,
        [
            (
                Some(2),
                Some("check".to_owned()),
                "The Project check exited with code 2.".to_owned()
            ),
            (
                Some(2),
                Some("check".to_owned()),
                "The Project check exited with code 2.".to_owned()
            ),
        ]
    );
}

#[laravel::test(app = app)]
async fn check_failure_still_spends_three_repair_attempts(_app: Application) {
    let group = group_task().await;
    for n in 1..=3_u8 {
        deliver(group.id, &format!("deliver-{n}"), &sha(n)).await;
        // A setup failure on the way neither spends an attempt nor resets the count.
        settle(group.id, setup_failure()).await.expect("a failure");
        assert_eq!(saved(group.id).await.check_failures, n - 1);
        settle(group.id, failure(1, "assertion failed"))
            .await
            .expect("a failure");
        assert_eq!(saved(group.id).await.check_failures, n, "attempt {n}");
        assert!(flagged(group.id).await.is_none(), "attempt {n}");
    }
    deliver(group.id, "deliver-4", &sha(4)).await;
    settle(group.id, failure(1, "assertion failed"))
        .await
        .expect("a failure");
    assert_eq!(flagged(group.id).await.unwrap().0, "check_failed");
}

#[test]
fn setup_recovery_delay_backs_off_and_stays_bounded() {
    use std::time::Duration;
    assert_eq!(setup_recovery_delay(1), Duration::from_secs(15));
    assert_eq!(setup_recovery_delay(2), Duration::from_secs(30));
    assert_eq!(setup_recovery_delay(4), Duration::from_secs(60));
    assert_eq!(setup_recovery_delay(u8::MAX), Duration::from_secs(60));
    assert_eq!(
        setup_recovery_delay(0),
        Duration::from_secs(15),
        "never runs again at once"
    );
    assert_eq!(
        setup_recovery_sleep(1),
        Duration::ZERO,
        "unit tests do not wait"
    );
}

#[laravel::test(app = app)]
async fn setup_recovery_attempt_ends_when_the_check_moves_on(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    let handoff = pending_check(group.id).await.unwrap().unwrap().handoff_id;
    assert_eq!(
        setup_recovery_attempt(group.id, handoff).await.unwrap(),
        None
    );

    settle(group.id, setup_failure()).await.expect("a failure");
    assert_eq!(
        setup_recovery_attempt(group.id, handoff).await.unwrap(),
        Some(1)
    );
    assert_eq!(
        setup_recovery_attempt(group.id, handoff + 1).await.unwrap(),
        None,
        "another delivery waits for nothing"
    );

    // A check that started again meanwhile holds an Operation: the delayed recovery leaves it alone.
    record_check(group.id, Uuid::new_v4()).await.unwrap();
    assert_eq!(
        setup_recovery_attempt(group.id, handoff).await.unwrap(),
        None
    );

    // The delivery passes and the task moves on to its reviewer.
    assert!(settle(group.id, failure(0, "ok")).await.is_none());
    assert_eq!(
        setup_recovery_attempt(group.id, handoff).await.unwrap(),
        None
    );
    assert_eq!(
        setup_recovery_attempt(group.id, handoff).await.unwrap(),
        None
    );
}

#[laravel::test(app = app)]
async fn setup_recovery_attempt_names_the_exact_recovery_a_timer_was_set_for(_app: Application) {
    let group = group_task().await.id;
    deliver(group, "deliver-1", &sha(1)).await;
    let handoff = pending_check(group).await.unwrap().unwrap().handoff_id;
    settle(group, setup_failure()).await.expect("a failure");
    assert_eq!(
        setup_recovery_attempt(group, handoff).await.unwrap(),
        Some(1)
    );

    // A restarted check fails to set up again: the timer set for recovery 1 must not run recovery 2 early.
    settle(group, setup_failure()).await.expect("a failure");
    let attempt = setup_recovery_attempt(group, handoff).await.unwrap();
    assert_eq!(attempt, Some(2));
    assert_ne!(attempt, Some(1), "recovery 1's timer finds nothing to run");
}
