//! Hub check settlements outlive the workflow in `task_checks`: one row per check Operation, one per handoff, kind
//! and commit without an Operation, so replaying a commandless or refused settlement never adds a row, while two
//! Operations on the same commit keep two.

use laravel::Application;

use super::review_guard_tests::{changes_on, deliver, group_task, review, sha};
use super::tests::app;
use super::*;

/// The task's kept checks: Operation, kind, status, exit code and summary, oldest first.
async fn kept(task: i64) -> Vec<(Option<String>, String, String, Option<i64>, String)> {
    tasks_store::sql(
        "SELECT operation_id, kind, status, exit_code, safe_summary FROM task_checks WHERE task_id = ?1 ORDER BY id",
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

/// Settles the pending check as `check_finished` does inside its transaction, after recording `operation` as the
/// check's Operation when there is one. Answers the pending check it settled, for a replay.
async fn settle(
    task: i64,
    operation: Option<Uuid>,
    kind: task_checks::Kind,
    result: impl FnOnce(Option<&'static str>) -> HostResult<Checked>,
) -> (PendingCheck, task_checks::Run, HostResult<Option<Refusal>>) {
    if let Some(id) = operation {
        // Only the recorded Operation matters here; `record_check` also publishes, which needs the Hub's outbox.
        let mut workflow = store::workflow(task).await.unwrap().unwrap();
        let Step::Checking {
            operation: recorded,
            ..
        } = &mut workflow.step
        else {
            panic!("the task is not checking");
        };
        *recorded = Some(id);
        store::save(task, &workflow).await.unwrap();
    }
    let pending = pending_check(task).await.unwrap().expect("a pending check");
    let refusal = check::refusal(task, &pending).await.unwrap();
    let run = task_checks::Run {
        kind,
        project: kind == task_checks::Kind::Command,
        refusal,
    };
    let settled = replay(task, &pending, run, result(refusal)).await;
    (pending, run, settled)
}

async fn replay(
    task: i64,
    pending: &PendingCheck,
    run: task_checks::Run,
    result: HostResult<Checked>,
) -> HostResult<Option<Refusal>> {
    Box::pin(tasks::transaction(Box::pin(settle_and_record(
        task,
        pending.handoff_id,
        pending.commit.clone(),
        run,
        result,
    ))))
    .await
    .map(|(failure, _)| failure)
}

fn unavailable() -> HostResult<Checked> {
    Err(Refusal::new(
        422,
        "instance.check_candidate_unavailable",
        "The checkout is not clean at the candidate commit.",
    ))
}

/// A check that ran with `exit_code` and `output`.
fn checked(exit_code: i64, output: &str) -> Checked {
    Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code,
        output: output.into(),
        report: None,
    }
}

/// A commandless verification is kept as `verification`. When the node finds no clean candidate the task stays in its
/// check with no Operation, so a replay of that settlement passes the workflow again; it keeps one row. A retry under a
/// new Operation on the same commit keeps its own row, and its own replay adds nothing.
#[laravel::test(app = app)]
async fn durable_task_checks_replayed_commandless_settlements_keep_one_row(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;

    let (pending, run, settled) = settle(group.id, None, task_checks::Kind::Verification, |_| {
        unavailable()
    })
    .await;
    assert!(settled.unwrap().is_some(), "the verification failed");
    assert!(
        replay(group.id, &pending, run, unavailable())
            .await
            .unwrap()
            .is_some()
    );
    let unverified = (
        None,
        "verification".to_owned(),
        "unverified".to_owned(),
        None,
        "instance.check_candidate_unavailable: The checkout is not clean at the candidate commit."
            .to_owned(),
    );
    assert_eq!(kept(group.id).await, std::slice::from_ref(&unverified));

    // Recovery retries the same delivery under a new Operation: a distinct row, which its replay keeps single.
    let retry = Uuid::new_v4();
    let (pending, run, settled) = settle(
        group.id,
        Some(retry),
        task_checks::Kind::Verification,
        |_| Ok(checked(0, "")),
    )
    .await;
    assert!(settled.unwrap().is_none(), "the retry verified");
    let unconfigured = (
        Some(retry.to_string()),
        "verification".to_owned(),
        "unconfigured".to_owned(),
        None,
        "Warning — No Project check configured. Verified the clean checkout of the candidate commit; no command ran.".to_owned(),
    );
    assert_eq!(
        kept(group.id).await,
        [unverified.clone(), unconfigured.clone()]
    );
    // The workflow moved on to the reviewer: the replay is stale and keeps nothing.
    let stale = replay(group.id, &pending, run, Ok(checked(0, "")))
        .await
        .unwrap_err();
    assert_eq!(stale.code, "tasks.stale_check");
    assert_eq!(kept(group.id).await, [unverified, unconfigured]);

    // A row from before the status reads as it was kept, and still counts for its delivery.
    tasks_store::sql(
        "UPDATE task_checks SET status = 'passed', exit_code = 0, safe_summary = 'The candidate commit verified.'
         WHERE operation_id = ?1",
    )
    .unwrap()
    .bind(retry.to_string())
    .statement()
    .await
    .unwrap();
    let legacy = task_checks::observation(group.id, group.id, &sha(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (legacy.status.as_str(), legacy.exit_code),
        ("passed", Some(0))
    );
    assert_eq!(legacy.warning(), None);
    assert!(legacy.admits(group.objectives.as_deref()));
    let listed = &task_checks::list(group.id, None).await.unwrap()[1];
    assert_eq!(listed["summary"], "The candidate commit verified.");
}

/// A run of a Project command and objective commands.
const COMMANDS: task_checks::Run = task_checks::Run {
    kind: task_checks::Kind::Command,
    project: true,
    refusal: None,
};

#[laravel::test(app = app)]
async fn durable_task_checks_without_a_project_command_are_unconfigured(_app: Application) {
    objective_settlement(task_checks::Run {
        project: false,
        ..COMMANDS
    })
    .await;
}

#[laravel::test(app = app)]
async fn durable_task_checks_with_a_project_command_still_pass(_app: Application) {
    objective_settlement(COMMANDS).await;
}

/// Objective commands without a Project command: the Operation's output and the kept row agree on `unconfigured` without
/// an exit code, each objective keeps its result in order, and a passing report changes neither. With a Project command
/// the same answer is a pass.
async fn objective_settlement(run: task_checks::Run) {
    let project = run.project;
    let mut group = group_task().await;
    group.objectives = Some(
        serde_json::from_value(json!([
            {"id":"b","position":1,"title":"B","verify_command":"true"},
            {"id":"a","position":2,"title":"A","verify_command":"true"}
        ]))
        .unwrap(),
    );
    tasks_store::save(&group, Utc::now()).await.unwrap();
    let run_id = format!("delivery-{project}");
    let turn = super::tests::accept(group.id, &run_id, Role::Implementer, "").await;
    let mut receipt = super::review_guard_tests::delivery_of(&sha(1));
    receipt["objective_evidence"] =
        json!([{"id":"b","evidence":"Ran it."},{"id":"a","evidence":"Ran it."}]);
    super::tests::observe_receipt(group.id, &turn, &run_id, &receipt).await;

    let pending = pending_check(group.id).await.unwrap().unwrap();
    let answer = || {
        let mut answer = checked(0, "TOKEN=synthetic-private-value");
        answer.report = Some(passing_report());
        answer.objective_results = serde_json::from_value(json!([
                {"id":"b","status":"passed","exit_code":0,"seconds":0.5,"output":"TOKEN=synthetic-private-value"},
                {"id":"a","status":"passed","exit_code":0,"seconds":0.25,"output":"ok"}
            ]))
            .unwrap();
        Ok(answer)
    };
    let settle = || {
        Box::pin(tasks::transaction(Box::pin(settle_and_record(
            group.id,
            pending.handoff_id,
            pending.commit.clone(),
            run,
            answer(),
        ))))
    };
    let (failure, output) = settle().await.unwrap();
    assert!(failure.is_none());
    assert_eq!(settle().await.unwrap_err().code, "tasks.stale_check");

    let rows = task_checks::list(group.id, None).await.unwrap();
    assert_eq!(rows.len(), 1);
    let (status, exit_code) = if project {
        ("passed", json!(0))
    } else {
        ("unconfigured", Value::Null)
    };
    for shown in [&output, &rows[0]] {
        assert_eq!(shown["status"], status);
        assert_eq!(shown["exit_code"], exit_code);
        let ids: Vec<_> = shown["objective_results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| (result["id"].as_str().unwrap(), &result["exit_code"]))
            .collect();
        assert_eq!(ids, [("b", &json!(0)), ("a", &json!(0))]);
        assert!(!shown.to_string().contains("synthetic-private-value"));
    }
    assert_eq!(rows[0]["kind"], "command");
    assert_eq!(rows[0]["report"].is_null(), !project);
    assert_eq!(output.get("steps").is_some(), project);
    assert_eq!(
        rows[0]["summary"],
        if project {
            "The task check passed."
        } else {
            "Warning — No Project check configured. Verified the clean checkout of the candidate commit and 2 passing objective commands."
        }
    );
    let live = task_checks::Observation::live(pending.handoff_id, &sha(1), run, &answer());
    let kept = task_checks::observation(group.id, group.id, &sha(1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (kept.warning(), kept.exit_code, &kept.report),
        (live.warning(), live.exit_code, &live.report)
    );
    assert_eq!(kept.warning().is_some(), !project);
}

/// A refusal of the rejected commit is kept as `refused` with no exit code and the refusal as its summary, never as a
/// failed command. The second consecutive refusal leaves the task in its check with no Operation; replaying it keeps
/// one row.
#[laravel::test(app = app)]
async fn durable_task_checks_replayed_refusals_stay_refusals(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    let first = Uuid::new_v4();
    let (_, _, settled) = settle(group.id, Some(first), task_checks::Kind::Command, |_| {
        Ok(checked(0, "all green"))
    })
    .await;
    assert!(settled.unwrap().is_none());
    review(group.id, "review-1", &changes_on(&sha(1), "Broken.")).await;

    // The same rejected commit again: refused without running, as `check::start` runs it.
    deliver(group.id, "deliver-2", &sha(1)).await;
    let refused = Uuid::new_v4();
    let output =
        |refusal: Option<&'static str>| Ok(checked(1, refusal.expect("the delivery is refused")));
    let (_, _, settled) = settle(group.id, Some(refused), task_checks::Kind::Command, output).await;
    assert_eq!(settled.unwrap().unwrap().code, "tasks.check_failed");
    deliver(group.id, "deliver-3", &sha(1)).await;
    let (pending, run, settled) = settle(group.id, None, task_checks::Kind::Command, output).await;
    assert_eq!(settled.unwrap().unwrap().code, "tasks.check_failed");
    assert!(matches!(
        store::workflow(group.id).await.unwrap().unwrap().step,
        Step::Checking {
            operation: None,
            ..
        }
    ));
    let replayed = replay(group.id, &pending, run, Ok(checked(1, NOTHING_CHANGED))).await;
    assert_eq!(replayed.unwrap().unwrap().code, "tasks.check_failed");

    let refusal = |operation: Option<Uuid>| {
        (
            operation.map(|id| id.to_string()),
            "command".to_owned(),
            "refused".to_owned(),
            None,
            NOTHING_CHANGED.to_owned(),
        )
    };
    assert_eq!(
        kept(group.id).await,
        [
            (
                Some(first.to_string()),
                "command".to_owned(),
                "passed".to_owned(),
                Some(0),
                "The Project check passed.".to_owned(),
            ),
            refusal(Some(refused)),
            refusal(None),
        ]
    );
}

/// A failed command keeps its exit code and a summary, never the raw output.
#[laravel::test(app = app)]
async fn durable_task_checks_keep_no_raw_output(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    let operation = Uuid::new_v4();
    let (_, _, settled) = settle(
        group.id,
        Some(operation),
        task_checks::Kind::Command,
        |_| Ok(checked(2, "token=hunter2 assertion failed")),
    )
    .await;
    assert_eq!(settled.unwrap().unwrap().code, "tasks.check_failed");
    let saved = store::workflow(group.id).await.unwrap().unwrap();
    let state = serde_json::to_string(&saved).unwrap();
    assert!(state.contains("assertion failed") && state.contains("[REDACTED]"));
    assert!(!state.contains("hunter2"));
    assert_eq!(state.matches("Project policy v1").count(), 1);
    let rows = kept(group.id).await;
    assert_eq!(
        rows,
        [(
            Some(operation.to_string()),
            "command".to_owned(),
            "failed".to_owned(),
            Some(2),
            "The Project check exited with code 2.".to_owned(),
        )]
    );
}

#[laravel::test(app = app)]
async fn dispatch_policy_failed_check_keeps_named_steps_and_redacted_tail(_app: Application) {
    let group = group_task().await;
    check::set_command(group.project_id, &json!("echo private-command"))
        .await
        .unwrap();
    deliver(group.id, "deliver-1", &sha(1)).await;
    let (_, _, settled) = settle(
        group.id, Some(Uuid::new_v4()), task_checks::Kind::Command, |_| {
            Ok(Checked {
                objective_results: vec![],
                project_exit_code: None,
                deliverables: Vec::new(),
                exit_code: 1,
                output: "TOKEN=synthetic-private-value\nassertion failed in cart.rs:19".into(),
                report: Some(serde_json::from_value(json!({
                    "status": "check_failure", "exit_code": 1,
                    "failures": {"check": 1, "setup": 0},
                    "steps": [
                        {"group": "orbit", "step": "fmt", "result": "passed"},
                        {"group": "orbit", "step": "cart tests", "result": "failed", "failure": "check"}
                    ]
                })).unwrap()),
            })
        }
    ).await;
    let error = settled.unwrap().unwrap();
    assert_eq!(error.code, "tasks.check_failed");
    assert!(!error.message.contains("synthetic-private-value"));
    let saved = store::workflow(group.id).await.unwrap().unwrap();
    let state = serde_json::to_string(&saved).unwrap();
    assert!(!state.contains("synthetic-private-value") && !state.contains("private-command"));
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            prompt: Some(prompt),
            ..
        },
        ..
    }) = saved.step
    else {
        panic!("expected a queued repair");
    };
    let (evidence, policy) = prompt.split_once("\nProject policy v1").unwrap();
    for expected in [
        sha(1).as_str(),
        "orbit / fmt: passed",
        "orbit / cart tests: failed (check)",
        "| assertion failed in cart.rs:19",
        "[REDACTED]",
    ] {
        assert!(evidence.contains(expected));
        assert!(!policy.contains(expected));
    }
    assert!(policy.contains("Do not run full test suites."));
    assert!(policy.contains("run a targeted compile or lint check on the crates you touched"));
    assert!(!policy.contains("task_check") && !policy.contains("check_results"));
    assert!(policy.contains("Write a delivery receipt"));
}

/// The queued reviewer prompt.
async fn reviewer_prompt(task: i64) -> String {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        id,
        turn: Turn::Pending {
            prompt: Some(prompt),
            ..
        },
        ..
    }) = workflow.step
    else {
        panic!("expected a queued turn, found {:?}", workflow.step)
    };
    assert_eq!(store::agent(id).await.unwrap().role, Role::Reviewer);
    prompt
}

fn passing_report() -> orbit_proto::instance_check::CheckReport {
    serde_json::from_value(json!({
        "status": "passed",
        "exit_code": 0,
        "steps": [{"group": "orbit", "step": "cargo test", "result": "passed"}],
    }))
    .unwrap()
}

/// The reviewer's prompt is built while the check settles, before its row is kept: it states the live settlement,
/// never one read back, so a settlement whose row is not kept yet still reaches the reviewer.
#[laravel::test(app = app)]
async fn durable_task_checks_the_reviewer_gets_the_check_before_its_row_is_kept(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    let pending = pending_check(group.id).await.unwrap().unwrap();
    let run = task_checks::Run {
        kind: task_checks::Kind::Command,
        project: true,
        refusal: None,
    };
    let result = Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 0,
        output: "12 passed".into(),
        report: Some(passing_report()),
    });
    let settled = Box::pin(tasks::transaction(Box::pin(settle_check(
        group.id,
        pending.handoff_id,
        pending.commit.clone(),
        run,
        result,
    ))))
    .await
    .unwrap();
    assert!(settled.is_none());
    assert!(kept(group.id).await.is_empty(), "nothing is kept yet");
    let prompt = reviewer_prompt(group.id).await;
    for expected in [
        format!(
            "- Verified check observations (from the Hub, for delivery handoff {} of {}):",
            pending.handoff_id,
            sha(1).as_str()
        ),
        "    - orbit / cargo test: passed".to_owned(),
        "    | 12 passed\n".to_owned(),
    ] {
        assert!(prompt.contains(&expected), "{expected}\n{prompt}");
    }
}

/// The settlement kept for the reviewer's candidate is the one the live prompt stated, minus its output.
#[laravel::test(app = app)]
async fn durable_task_checks_keep_the_reviewers_observation(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    let secret = "cd".repeat(32);
    let output = format!("12 passed\ntoken {secret}");
    let operation = Uuid::new_v4();
    let (pending, run, settled) = settle(
        group.id,
        Some(operation),
        task_checks::Kind::Command,
        |_| {
            Ok(Checked {
                objective_results: vec![],
                project_exit_code: None,
                deliverables: Vec::new(),
                exit_code: 0,
                output: output.clone(),
                report: Some(passing_report()),
            })
        },
    )
    .await;
    assert!(settled.unwrap().is_none());
    let prompt = reviewer_prompt(group.id).await;
    assert!(prompt.contains("    | 12 passed\n"), "{prompt}");
    assert!(!prompt.contains(&secret), "{prompt}");

    let live = task_checks::Observation::live(
        pending.handoff_id,
        &pending.commit,
        run,
        &Ok(Checked {
            objective_results: vec![],
            project_exit_code: None,
            deliverables: Vec::new(),
            exit_code: 0,
            output,
            report: Some(passing_report()),
        }),
    );
    let kept = task_checks::observation(group.id, group.id, &sha(1))
        .await
        .unwrap()
        .expect("the check is kept");
    assert_eq!(kept.output, None);
    assert_eq!(
        task_checks::Observation {
            output: None,
            ..live
        },
        kept
    );
    // Another commit of the same work has no kept check.
    assert!(
        task_checks::observation(group.id, group.id, &sha(2))
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = app)]
async fn objective_check_missing_agent_results_hold_the_delivery_without_review(_app: Application) {
    let mut group = group_task().await;
    group.objectives = Some(
        serde_json::from_value(json!([
            {"id":"api","position":1,"title":"Queries","verify_command":"test -f api"}
        ]))
        .unwrap(),
    );
    tasks_store::save(&group, Utc::now()).await.unwrap();
    let turn = super::tests::accept(group.id, "delivery", Role::Implementer, "").await;
    let mut receipt = super::review_guard_tests::delivery_of(&sha(1));
    receipt["objective_evidence"] = json!([{"id":"api","evidence":"Inspected locally"}]);
    super::tests::observe_receipt(group.id, &turn, "delivery", &receipt).await;

    let (pending, _, settled) = settle(
        group.id,
        Some(Uuid::new_v4()),
        task_checks::Kind::Command,
        |_| {
            let mut reply = checked(0, "ok");
            reply.report = Some(passing_report());
            Ok(reply)
        },
    )
    .await;
    assert_eq!(
        settled.unwrap().unwrap().code,
        "instance.check_reply_invalid"
    );
    assert_eq!(kept(group.id).await[0].2, "error");
    let held = pending_check(group.id).await.unwrap().unwrap();
    assert_eq!(held.handoff_id, pending.handoff_id);
    assert_eq!(held.commit, sha(1));
    assert!(held.operation.is_none());
}
