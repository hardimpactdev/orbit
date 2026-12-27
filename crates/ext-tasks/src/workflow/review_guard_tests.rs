//! The review round guard: an unchanged candidate is refused, and a delivery loop stops with `review_limit` at the first
//! review that leaves no fewer blockers than the one before, or after four.

use laravel::Application;
use orbit_extension::task_merge::FeedbackSource;

use super::tests::{
    accept, app, finished, insert_task, observation, observe_receipt, project, recovery_of, settled,
};
use super::*;

/// A run of the Project command that was not refused.
const COMMAND_RUN: task_checks::Run = task_checks::Run {
    kind: task_checks::Kind::Command,
    refusal: None,
};

pub(super) fn sha(n: u8) -> Commit {
    Commit::parse(&format!("{n:040x}")).unwrap()
}

pub(super) fn delivery_of(commit: &Commit) -> Value {
    json!({
        "candidate_commit": commit.as_str(),
        "check_results": [{"command": "cargo test", "status": "passed"}],
        "objective_evidence":[{"id":"test","evidence":"Checked checkout."}], "verification_summary": "The targeted tests passed.",
    })
}

pub(super) fn changes_on(commit: &Commit, finding: &str) -> Value {
    json!({
        "verdict": "changes_requested",
        "commit": commit.as_str(),
        "blocking_findings": [{"category": "regression", "description": finding}],
    })
}

pub(super) fn approval_of(commit: &Commit) -> Value {
    json!({
        "verdict": "approved","objective_evidence":[{"id":"test","evidence":"Checked checkout."}],
        "commit": commit.as_str(),
        "blocking_findings": [],
        "title": "Fix checkout",
        "body": "Describe what changed.",
    })
}

pub(super) fn blocker(id: &str, description: &str) -> Value {
    json!({
        "id": id,
        "category": "regression",
        "description": description,
        "resolution_condition": format!("{description} no longer happens."),
    })
}

/// A change request with an outcome for each earlier finding and the `new` blockers.
pub(super) fn blocked(commit: &Commit, outcomes: &[(&str, &str)], new: &[Value]) -> Value {
    let outcomes: Vec<_> = outcomes
        .iter()
        .map(|(id, outcome)| json!({"id": id, "outcome": outcome, "evidence": "Read the repair."}))
        .collect();
    let mut verdict = json!({
        "verdict": "changes_requested",
        "commit": commit.as_str(),
        "blocking_findings": new,
    });
    if !outcomes.is_empty() {
        verdict["finding_outcomes"] = json!(outcomes);
    }
    verdict
}

pub(super) fn approve_resolved(commit: &Commit, ids: &[&str]) -> Value {
    let mut verdict = approval_of(commit);
    verdict["finding_outcomes"] = ids
        .iter()
        .map(|id| json!({"id": id, "outcome": "resolved", "evidence": "Read the repair."}))
        .collect();
    verdict
}

/// A verdict that leaves exactly `count` blockers: it keeps the oldest unresolved ones, resolves the rest and raises new
/// regressions for what is missing.
async fn leaving(task: i64, commit: &Commit, count: usize) -> Value {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let inventory = workflow.review.history.inventory();
    let ids: Vec<_> = inventory
        .unresolved
        .unwrap()
        .iter()
        .map(|finding| finding.id.unwrap().to_string())
        .collect();
    let outcomes: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(at, id)| {
            (
                id.as_str(),
                if at < count {
                    "still_blocking"
                } else {
                    "resolved"
                },
            )
        })
        .collect();
    if count == 0 {
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        return approve_resolved(commit, &ids);
    }
    let new: Vec<_> = (0..count.saturating_sub(ids.len()))
        .map(|n| {
            let mut new = blocker(
                &format!("F{}", usize::from(inventory.used) + n + 1),
                "It breaks",
            );
            if inventory.repair {
                new["repair_regression"] = json!("introduced");
            }
            new
        })
        .collect();
    blocked(commit, &outcomes, &new)
}

/// The task's attention reason and message.
pub(super) async fn flagged(task: i64) -> Option<(String, String)> {
    tasks::find(task).await.unwrap().attention.map(|attention| {
        (
            attention.reason.as_str().to_owned(),
            attention.message.unwrap_or_default(),
        )
    })
}

/// The implementer delivers `commit` in run `run`.
pub(super) async fn deliver(task: i64, run: &str, commit: &Commit) {
    let turn = accept(task, run, Role::Implementer, "").await;
    observe_receipt(task, &turn, run, &delivery_of(commit)).await;
}

/// The check Operation as `check::start` runs it, minus the node: a refused delivery fails with the refusal, any
/// other passes. Returns the check's failure.
pub(super) async fn run_check(task: i64) -> Option<Refusal> {
    let pending = pending_check(task).await.unwrap().expect("a pending check");
    let refused = check::refusal(task, &pending).await.unwrap();
    let result = Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: i64::from(refused.is_some()),
        output: refused.unwrap_or("ok").into(),
        report: None,
    });
    let run = task_checks::Run {
        kind: task_checks::Kind::Command,
        refusal: refused,
    };
    Box::pin(tasks::transaction(async {
        Box::pin(settle_and_record(
            task,
            pending.handoff_id,
            pending.commit,
            run,
            result,
        ))
        .await
    }))
    .await
    .unwrap()
    .0
}

/// The reviewer answers in run `run` with `verdict`.
pub(super) async fn review(task: i64, run: &str, verdict: &Value) {
    let turn = accept(task, run, Role::Reviewer, "").await;
    observe_receipt(task, &turn, run, verdict).await;
}

/// One full round: deliver `commit`, pass the check, and get `verdict` on it.
pub(super) async fn round(task: i64, n: &str, commit: &Commit, verdict: &Value) {
    deliver(task, &format!("deliver-{n}"), commit).await;
    assert!(
        run_check(task).await.is_none(),
        "round {n}: the check passes"
    );
    review(task, &format!("review-{n}"), verdict).await;
}

/// The queued prompt of the active implementer turn.
pub(super) async fn implementer_prompt(task: i64) -> String {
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
        panic!("expected a queued agent turn, found {:?}", workflow.step)
    };
    assert_eq!(store::agent(id).await.unwrap().role, Role::Implementer);
    prompt
}

pub(super) async fn start(task: i64) -> bool {
    tasks::transaction(async { prepare_start(task).await })
        .await
        .unwrap()
}

pub(super) async fn group_task() -> Row {
    project().await;
    let mut group = insert_task(None).await;
    group.objectives = Some(vec![crate::objective::review("test", "Check checkout")]);
    tasks_store::save(&group, Utc::now()).await.unwrap();
    let initial = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    group
}

fn assert_review_limit(flag: Option<(String, String)>, expected: &[&str]) {
    let (reason, message) = flag.expect("the task needs attention");
    assert_eq!(reason, "review_limit");
    for text in expected {
        assert!(message.contains(text), "{text}\n{message}");
    }
}

/// deliver(A) → `changes_requested`(A) → deliver(A): the check is refused without running and no reviewer turn is
/// queued; repeating the exact same rejected SHA fails fast on the second consecutive refusal (`check_failed`).
#[laravel::test(app = app)]
async fn a_delivery_of_the_rejected_commit_is_refused_and_ends_in_check_failed(_app: Application) {
    let group = group_task().await;
    let a = sha(0xa);
    round(group.id, "1", &a, &changes_on(&a, "Empty carts crash.")).await;

    // First refusal queues one repair turn with the refusal and blocking findings.
    deliver(group.id, "deliver-2", &a).await;
    let failure = run_check(group.id).await.expect("the delivery is refused");
    assert_eq!(failure.code, "tasks.check_failed");
    assert!(
        failure.message.contains("Nothing changed since the review"),
        "{}",
        failure.message
    );
    let prompt = implementer_prompt(group.id).await;
    assert!(
        prompt.contains("Nothing changed since the review"),
        "{prompt}"
    );
    assert!(prompt.contains("Empty carts crash."), "{prompt}");
    assert!(flagged(group.id).await.is_none());

    // Second consecutive delivery of the exact same unchanged SHA fails fast to `check_failed`.
    deliver(group.id, "deliver-3", &a).await;
    let failure = run_check(group.id).await.expect("the delivery is refused");
    assert!(failure.message.contains("Nothing changed since the review"));
    let (reason, message) = flagged(group.id).await.expect("check_failed");
    assert_eq!(reason, "check_failed");
    assert!(
        message.contains("Nothing changed since the review"),
        "{message}"
    );
    assert!(matches!(
        store::workflow(group.id).await.unwrap().unwrap().step,
        Step::Checking { .. }
    ));
}

/// `task:start` after the unchanged candidate's `check_failed` sends one implementer turn with the refusal and the
/// findings, instead of checking the same commit again; the next new commit is checked and reviewed.
#[laravel::test(app = app)]
async fn task_start_after_the_unchanged_refusal_sends_a_new_implementer_turn(_app: Application) {
    let group = group_task().await;
    let a = sha(0xa);
    round(group.id, "1", &a, &changes_on(&a, "Empty carts crash.")).await;
    for n in 2..=3 {
        deliver(group.id, &format!("deliver-{n}"), &a).await;
        run_check(group.id).await.expect("the delivery is refused");
    }
    assert_eq!(flagged(group.id).await.unwrap().0, "check_failed");

    assert!(start(group.id).await);
    assert!(pending_check(group.id).await.unwrap().is_none());
    let prompt = implementer_prompt(group.id).await;
    assert!(
        prompt.contains("Nothing changed since the review"),
        "{prompt}"
    );
    assert!(prompt.contains("Empty carts crash."), "{prompt}");
    assert_eq!(recovery_of(group.id).await, Recovery::Dispatch);

    // The failed check count is back to zero: a failed check of a new commit is repaired, not flagged.
    let b = sha(0xb);
    deliver(group.id, "deliver-6", &b).await;
    assert!(run_check(group.id).await.is_none());
    review(group.id, "review-6", &approval_of(&b)).await;
    assert_eq!(
        tasks::find(group.id).await.unwrap().status,
        "waiting_for_review"
    );
}

/// Submitting the exact same failing HEAD SHA twice consecutively fails fast to `check_failed`
/// instead of burning four repair rounds.
#[laravel::test(app = app)]
async fn consecutive_identical_sha_check_failures_fail_fast(_app: Application) {
    let same = group_task().await;
    let a = sha(0xa);
    deliver(same.id, "d1", &a).await;
    let pending = pending_check(same.id).await.unwrap().unwrap();
    let failed = Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 1,
        output: "tests failed".into(),
        report: None,
    });
    let err = settle_check(
        same.id,
        pending.handoff_id,
        pending.commit,
        COMMAND_RUN,
        failed,
    )
    .await
    .unwrap()
    .expect("check failed");
    assert_eq!(err.code, "tasks.check_failed");
    assert!(flagged(same.id).await.is_none());

    deliver(same.id, "d2", &a).await;
    let pending = pending_check(same.id).await.unwrap().unwrap();
    let failed = Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 1,
        output: "tests failed again".into(),
        report: None,
    });
    let err = settle_check(
        same.id,
        pending.handoff_id,
        pending.commit,
        COMMAND_RUN,
        failed,
    )
    .await
    .unwrap()
    .expect("check failed");
    assert_eq!(err.code, "tasks.check_failed");
    let (reason, message) = flagged(same.id).await.expect("fast-failed check_failed");
    assert_eq!(reason, "check_failed");
    assert!(message.contains("twice consecutively"), "{message}");
}

/// Distinct failing commits still receive three consecutive repair turns before flagging `check_failed`.
#[laravel::test(app = app)]
async fn distinct_failing_commits_keep_the_three_repair_attempt_budget(_app: Application) {
    let distinct = group_task().await;
    for (n, byte) in [(1, 0x1_u8), (2, 0x2), (3, 0x3)] {
        let c = sha(byte);
        deliver(distinct.id, &format!("d-{n}"), &c).await;
        let pending = pending_check(distinct.id).await.unwrap().unwrap();
        let failed = Ok(Checked {
            objective_results: vec![],
            project_exit_code: None,
            deliverables: Vec::new(),
            exit_code: 1,
            output: format!("failure {n}"),
            report: None,
        });
        assert!(
            settle_check(
                distinct.id,
                pending.handoff_id,
                pending.commit,
                COMMAND_RUN,
                failed
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(flagged(distinct.id).await.is_none(), "round {n}");
    }
    let fourth = sha(0x4);
    deliver(distinct.id, "d-4", &fourth).await;
    let pending = pending_check(distinct.id).await.unwrap().unwrap();
    let failed = Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 1,
        output: "failure 4".into(),
        report: None,
    });
    assert!(
        settle_check(
            distinct.id,
            pending.handoff_id,
            pending.commit,
            COMMAND_RUN,
            failed
        )
        .await
        .unwrap()
        .is_some()
    );
    assert_eq!(flagged(distinct.id).await.unwrap().0, "check_failed");
}

/// Every case runs until it stops or is approved: the blockers each review leaves, and what stops the last one.
#[laravel::test(app = app)]
async fn review_progress_bounds_rounds(_app: Application) {
    type Case<'a> = (&'a [usize], Option<(&'a str, &'a str)>);
    let first = group_task().await;
    let cases: [Case<'_>; 8] = [
        (&[3, 3], Some(("not converging", "3 → 3"))),
        (&[2, 3], Some(("not converging", "2 → 3"))),
        (&[4, 2, 2], Some(("not converging", "4 → 2 → 2"))),
        (
            &[5, 4, 3, 2],
            Some(("Review limit reached", "5 → 4 → 3 → 2")),
        ),
        (&[4, 3, 1, 0], None),
        (&[2, 0], None),
        (&[0], None),
        (
            &[4, 3, 1, 1],
            Some(("Review limit reached", "4 → 3 → 1 → 1")),
        ),
    ];
    for (case, (counts, stopped)) in cases.into_iter().enumerate() {
        let task = if case == 0 {
            first.id
        } else {
            let mut group = insert_task(None).await;
            group.objectives = Some(vec![crate::objective::review("test", "Check checkout")]);
            tasks_store::save(&group, Utc::now()).await.unwrap();
            let initial = queue(&group, Role::Implementer, None, "Implement first.")
                .await
                .unwrap();
            store::save(group.id, &initial).await.unwrap();
            group.id
        };
        for (at, count) in counts.iter().enumerate() {
            let head = sha(u8::try_from(case * 10 + at + 1).unwrap());
            let run = format!("{case}-{at}");
            checked(task, &run, &head).await;
            let verdict = leaving(task, &head, *count).await;
            review(task, &format!("review-{run}"), &verdict).await;
            let last = at + 1 == counts.len();
            assert_eq!(
                flagged(task).await.is_some(),
                last && stopped.is_some(),
                "{counts:?} after review {}",
                at + 1
            );
            if *count > 0 {
                let workflow = store::workflow(task).await.unwrap().unwrap();
                assert_eq!(workflow.review.history.completed(), at + 1, "{counts:?}");
                assert_eq!(
                    recovery_of(task).await,
                    if last {
                        Recovery::None
                    } else {
                        Recovery::Dispatch
                    },
                    "{counts:?}"
                );
            }
        }
        if let Some((why, history)) = stopped {
            assert_review_limit(flagged(task).await, &[why, history, "F1 [regression]"]);
            assert!(implementer_prompt(task).await.contains("F1 [regression]"));
            assert_eq!(tasks::find(task).await.unwrap().status, "running");
            assert!(!dispatch_pending(task).await.unwrap());
        } else {
            assert_eq!(
                tasks::find(task).await.unwrap().status,
                "waiting_for_review"
            );
            assert!(
                store::workflow(task)
                    .await
                    .unwrap()
                    .unwrap()
                    .review
                    .is_unset()
            );
        }
    }
}

/// `task:start` after a loop that did not converge sends one more repair in the same loop. After its fourth review only
/// guidance goes on, and that explicit correction begins a new loop whose first review covers the whole change and still
/// decides what is unresolved.
#[laravel::test(app = app)]
async fn task_start_keeps_the_loop_and_a_correction_after_its_last_review_begins_the_next(
    _app: Application,
) {
    let task = group_task().await.id;
    let step = async |n: u8, count: usize| {
        checked(task, &n.to_string(), &sha(n)).await;
        let prompt = reviewer_turn(task).await.2;
        let verdict = leaving(task, &sha(n), count).await;
        review(task, &format!("review-{n}"), &verdict).await;
        prompt
    };
    step(1, 3).await;
    step(2, 3).await;
    assert_review_limit(flagged(task).await, &["not converging", "one more round"]);
    let release = async |guidance: Option<&'static str>| {
        let row = tasks::find(task).await.unwrap();
        check_guidance(&row, guidance).await?;
        tasks::transaction(Box::pin(prepare_start_with(task, guidance))).await?;
        tasks_store::clear(task, Utc::now()).await.unwrap();
        Ok::<_, Refusal>(())
    };
    release(None).await.unwrap();
    assert!(step(3, 2).await.contains("- Repair review:"));
    assert!(flagged(task).await.is_none(), "3 → 2 goes on");
    step(4, 1).await;
    assert_review_limit(
        flagged(task).await,
        &["Review limit reached", "3 → 3 → 2 → 1"],
    );

    let before = json!(store::workflow(task).await.unwrap().unwrap());
    assert_eq!(release(None).await.unwrap_err().code, "tasks.not_ready");
    assert_eq!(json!(store::workflow(task).await.unwrap().unwrap()), before);

    release(Some("Compute the total on the server."))
        .await
        .unwrap();
    let prompt = step(5, 2).await;
    assert!(prompt.contains("- First review:") && !prompt.contains("Repair diff:"));
    assert!(prompt.contains("- Unresolved findings (1). New ones start at F4:"));
    assert!(
        flagged(task).await.is_none(),
        "the first review of a loop never stops it"
    );
    let workflow = store::workflow(task).await.unwrap().unwrap();
    assert_eq!(workflow.review.history.completed(), 1);
    step(6, 0).await;
    assert!(flagged(task).await.is_none());
    assert_eq!(
        tasks::find(task).await.unwrap().status,
        "waiting_for_review"
    );
}

/// One budget covers every way a repair starts, and red CI has its own.
#[laravel::test(app = super::wake_tests::app)]
async fn review_progress_survives_join_and_resume(_app: Application) {
    let task = dispatchable().await;
    let completed = async || {
        let workflow = store::workflow(task).await.unwrap().unwrap();
        (
            workflow.review.history.completed(),
            workflow.review.history.endpoint().cloned(),
        )
    };
    // Review 1 with red CI: join sends both, counts the review once and one CI repair.
    let head = publish_checked(task, 1).await;
    let verdict = leaving(task, &head, 4).await;
    review(task, "review-1", &verdict).await;
    assert_eq!(
        completed().await,
        (1, Some(sha(1))),
        "counted before it is applied"
    );
    observe_ci(task, &head, CiOutcome::Red, None).await.unwrap();
    for joined in [true, false] {
        assert_eq!(
            tasks::transaction(join(task, &head, Some("lint failed")))
                .await
                .unwrap(),
            joined
        );
    }
    assert_eq!(completed().await, (1, Some(sha(1))));
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 1);
    let prompt = implementer_prompt(task).await;
    assert!(prompt.contains("lint failed") && prompt.contains("F4 [regression]"));

    // A failed check sends another repair turn, and an unchanged candidate is refused: neither is a review.
    deliver(task, "unchanged", &sha(1)).await;
    assert!(run_check(task).await.is_some());
    assert!(implementer_prompt(task).await.contains("F4 [regression]"));
    assert_eq!(completed().await, (1, Some(sha(1))));

    // The next review gives way to a conflict before it is sent. The round keeps the budget, endpoint and findings.
    let head = publish_checked(task, 2).await;
    let implementer = store::agent_for(task, Role::Implementer).await.unwrap();
    let round = MergeRound {
        head: head.clone(),
        base: sha(0xb0),
        base_branch: "main".into(),
    };
    tasks::transaction(begin_merge_round(
        task,
        implementer,
        round.clone(),
        Uuid::now_v7(),
        "Merge main.",
    ))
    .await
    .unwrap();
    assert_eq!(completed().await, (1, Some(sha(1))));
    checked(task, "3", &sha(3)).await;
    let prompt = reviewer_turn(task).await.2;
    assert!(
        prompt.contains("- Unresolved findings (4). New ones start at F5:"),
        "{prompt}"
    );
    let scope = format!("- Repair diff: {}..{}\n", sha(1).as_str(), sha(3).as_str());
    assert!(prompt.contains(&scope) && prompt.contains("leaves out the changes that came only"));
    publish(task, &sha(3)).await;

    // Review 2 goes down. A duplicate receipt, a reload and a resume count nothing again.
    let verdict = leaving(task, &sha(3), 3).await;
    review(task, "review-2", &verdict).await;
    for returned in [true, false] {
        assert_eq!(
            tasks::transaction(return_findings(task, &sha(3), None))
                .await
                .unwrap(),
            returned
        );
    }
    let saved = store::workflow(task).await.unwrap().unwrap();
    store::save(task, &saved).await.unwrap();
    assert!(!start(task).await);
    assert_eq!(completed().await, (2, Some(sha(3))));

    // Review 3 does not, and a conflict on the same head cannot start another automatic repair.
    let head = publish_checked(task, 4).await;
    let verdict = leaving(task, &head, 3).await;
    review(task, "review-3", &verdict).await;
    tasks::transaction(begin_merge_round(
        task,
        implementer,
        MergeRound { head, ..round },
        Uuid::now_v7(),
        "Merge main.",
    ))
    .await
    .unwrap();
    assert_review_limit(flagged(task).await, &["not converging", "4 → 3 → 3"]);
    assert!(!dispatch_pending(task).await.unwrap());
    assert_eq!(recovery_of(task).await, Recovery::None);
    assert_eq!(completed().await, (3, Some(sha(4))));

    // The released round is review 4. Red CI joins it with the second CI repair still unspent: the loop stops anyway.
    assert!(start(task).await);
    tasks_store::clear(task, Utc::now()).await.unwrap();
    let head = publish_checked(task, 5).await;
    let verdict = leaving(task, &head, 2).await;
    review(task, "review-4", &verdict).await;
    observe_ci(task, &head, CiOutcome::Red, None).await.unwrap();
    assert!(
        !tasks::transaction(join(task, &head, Some("lint failed again")))
            .await
            .unwrap()
    );
    assert_review_limit(
        flagged(task).await,
        &["Review limit reached", "4 → 3 → 3 → 2", "lint failed again"],
    );
    assert!(!dispatch_pending(task).await.unwrap());
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 2);

    // A correction begins the next loop. Approval closes it, and red CI on the approved head starts at review 1.
    tasks::transaction(Box::pin(prepare_start_with(task, Some("Start over."))))
        .await
        .unwrap();
    tasks_store::clear(task, Utc::now()).await.unwrap();
    assert_eq!(completed().await, (0, None));
    let head = publish_checked(task, 6).await;
    let verdict = leaving(task, &head, 0).await;
    review(task, "review-5", &verdict).await;
    observe_ci(task, &head, CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(tasks::transaction(join(task, &head, None)).await.unwrap());
    assert!(flagged(task).await.is_none());
    assert_eq!(completed().await, (0, None));
}

/// A workflow saved before the history was kept: its rounds stay spent, its last findings are numbered from the stored
/// receipt, and a verdict that reports no outcome for them resolves nothing.
#[laravel::test(app = app)]
async fn a_legacy_round_keeps_its_budget_and_never_counts_as_progress(_app: Application) {
    let task = group_task().await.id;
    checked(task, "1", &sha(1)).await;
    let mut old = changes_on(&sha(1), "Totals are wrong.");
    old["blocking_findings"]
        .as_array_mut()
        .unwrap()
        .push(json!({"category": "race", "description": "Racy."}));
    review(task, "review-1", &old).await;
    let legacy = async |count: u8| {
        let mut state = json!(store::workflow(task).await.unwrap().unwrap());
        state["review"].as_object_mut().unwrap().remove("history");
        state["review"]["count"] = json!(count);
        tasks_store::sql("UPDATE task_workflows SET state = ?2 WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .bind(state.to_string())
            .statement()
            .await
            .unwrap();
        // What the earlier version stored had no IDs.
        tasks_store::sql(
            "UPDATE task_handoffs SET receipt = ?2 WHERE task_id = ?1 AND kind = 'review'",
        )
        .unwrap()
        .bind(task)
        .bind(old.to_string())
        .statement()
        .await
        .unwrap();
    };
    legacy(2).await;
    let recovered = store::workflow(task).await.unwrap().unwrap().review.history;
    assert_eq!(
        (recovered.completed(), recovered.endpoint()),
        (2, Some(&sha(1)))
    );
    checked(task, "2", &sha(2)).await;
    let prompt = reviewer_turn(task).await.2;
    assert!(prompt.contains("- Unresolved findings (2). New ones start at F3:\n  - F1 [regression] Totals are wrong.\n  - F2 [race] Racy."), "{prompt}");
    // One blocker without outcomes looks like fewer than two, but proves neither of them resolved.
    let secret = "ab".repeat(32);
    review(
        task,
        "review-2",
        &changes_on(&sha(2), &format!("Logs {secret}.")),
    )
    .await;
    assert!(
        !flagged(task).await.unwrap().1.contains(&secret),
        "the message is redacted"
    );
    assert_review_limit(
        flagged(task).await,
        &[
            "not converging",
            "unknown → 2 → 3",
            "F1 [regression]",
            "F2 [race]",
            "F3 [regression]",
        ],
    );
}

/// A fix-up round after publication is its own piece of work: it starts at zero, whatever the rounds before it.
#[laravel::test(app = super::wake_tests::app)]
async fn task_review_boundary_fixup_starts_a_fresh_reviewer_for_each_commit(_app: Application) {
    let group = group_task().await;
    for (n, count) in [(1, 2), (2, 1), (3, 0)] {
        checked(group.id, &n.to_string(), &sha(n)).await;
        let verdict = leaving(group.id, &sha(n), count).await;
        review(group.id, &format!("review-{n}"), &verdict).await;
    }
    assert_eq!(
        tasks::find(group.id).await.unwrap().status,
        "waiting_for_review"
    );

    // GitHub feedback opens a parent repair on the approved commit, as `record_feedback` does.
    let feedback = GitHubFeedback {
        repository: "owner/name".into(),
        source: FeedbackSource::Review(1),
        reviewer: 7,
        url: "https://github.com/owner/name/pull/1#review-1".into(),
        body: "Rename the helper.".into(),
        location: None,
        commit: Some(sha(3)),
    };
    let reviewer = store::agent_for(group.id, Role::Reviewer).await.unwrap();
    let previous = store::agent(reviewer)
        .await
        .unwrap()
        .conversation_id
        .unwrap();
    tasks::transaction(begin_fixup(
        group.id,
        &feedback.source.key(),
        &feedback::brief(&feedback),
    ))
    .await
    .unwrap();
    let mut prior = previous.clone();
    for (n, count) in [(4, 3), (5, 2)] {
        let commit = sha(n);
        checked(group.id, &n.to_string(), &commit).await;
        let verdict = leaving(group.id, &commit, count).await;
        review(group.id, &format!("review-{n}"), &verdict).await;
        assert!(flagged(group.id).await.is_none(), "fix-up round {n}");
        assert!(tasks_store::subtasks(group.id).await.unwrap().is_empty());
        let id = store::agent_for(group.id, Role::Reviewer).await.unwrap();
        let conversation = store::agent(id).await.unwrap().conversation_id.unwrap();
        assert_ne!(conversation, previous);
        assert_ne!(conversation, prior);
        prior = conversation;
    }
    checked(group.id, "6", &sha(6)).await;
    let verdict = leaving(group.id, &sha(6), 2).await;
    review(group.id, "review-6", &verdict).await;
    assert_review_limit(flagged(group.id).await, &["3 → 2 → 2"]);
    assert_eq!(recovery_of(group.id).await, Recovery::None);
}

/// The count and the rejected commit live in the saved workflow: a nudged delivery of the rejected commit is still
/// refused, the count survives a reload, and saved state written before the guard still loads.
#[laravel::test(app = app)]
async fn the_round_count_survives_a_nudge_and_a_reload(_app: Application) {
    let group = group_task().await;
    let a = sha(0xa);
    checked(group.id, "1", &a).await;
    let verdict = leaving(group.id, &a, 3).await;
    review(group.id, "review-1", &verdict).await;

    // The implementer's turn ends without a receipt and is nudged; the nudged delivery names the rejected commit.
    let turn = accept(group.id, "deliver-2", Role::Implementer, "F3 [regression]").await;
    let ended = observation(&turn.1, "finished-deliver-2", finished("deliver-2"));
    assert!(super::tests::apply(group.id, &ended).await);
    let (settle, files) = settled("deliver-2", &[("deliver-2", ReceiptFile::Missing)]);
    let missing = observation(&turn.1, "settled-deliver-2", settle);
    assert!(super::tests::apply_with(group.id, &missing, &files).await);
    let nudged = accept(
        group.id,
        "nudge-2",
        Role::Implementer,
        "without a valid delivery",
    )
    .await;
    observe_receipt(group.id, &nudged, "nudge-2", &delivery_of(&a)).await;
    let failure = run_check(group.id)
        .await
        .expect("the nudged delivery is refused");
    assert!(failure.message.contains("Nothing changed since the review"));

    deliver(group.id, "deliver-3", &sha(0xb)).await;
    assert!(run_check(group.id).await.is_none());
    let verdict = leaving(group.id, &sha(0xb), 2).await;
    review(group.id, "review-3", &verdict).await;

    // A reload reads the count back from the saved state.
    let saved = tasks_store::sql("SELECT state FROM task_workflows WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    let state: Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(
        state["review"]["history"]["rounds"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "{state}"
    );
    assert_eq!(state["review"]["rejected"], sha(0xb).as_str(), "{state}");
    let reloaded: Workflow = serde_json::from_str(&saved).unwrap();
    store::save(group.id, &reloaded).await.unwrap();

    checked(group.id, "4", &sha(0xc)).await;
    let verdict = leaving(group.id, &sha(0xc), 2).await;
    review(group.id, "review-4", &verdict).await;
    assert_review_limit(flagged(group.id).await, &["3 → 2 → 2"]);

    // Saved state written before the guard has no count: it loads, and its piece of work starts at zero.
    let mut old = state.clone();
    old.as_object_mut().unwrap().remove("review");
    let old: Workflow = serde_json::from_value(old).unwrap();
    assert_eq!(serde_json::to_value(&old).unwrap().get("review"), None);
}

/// An interactive task's user-directed edit turns are not review rounds; the review after `task:finish` is.
#[laravel::test(app = app)]
async fn interactive_edit_turns_do_not_count_and_the_review_after_finish_does(_app: Application) {
    project().await;
    let id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("test", "Check checkout")]),
            project_id: 1,
            title: "Interactive Mac edit",
            brief: "Edit the macOS app",
            status: "running",
            issue: None,
            runner: None,
            mode: Some(crate::model::TaskMode::Interactive),
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(prepare_start(id).await.unwrap());

    // Four edit turns, each delivering a commit, as task:turn sends them.
    for n in 1..=4u8 {
        if n > 1 {
            let mut workflow = store::workflow(id).await.unwrap().unwrap();
            let Step::InteractiveIdle { agent_id, .. } = workflow.step else {
                panic!("expected the interactive task idle")
            };
            workflow.step = Step::Agent(ActiveAgent {
                id: agent_id,
                candidate: None,
                nudged: false,
                settled: Vec::new(),
                handoffs: Vec::new(),
                review_dispatch: None,
                turn: Turn::Pending {
                    request_id: Uuid::new_v4(),
                    prompt: Some("Make the button blue.".into()),
                    event_id: None,
                    buffered: Vec::new(),
                },
            });
            store::save(id, &workflow).await.unwrap();
        }
        deliver(id, &format!("edit-{n}"), &sha(n)).await;
        assert!(flagged(id).await.is_none());
    }

    // task:finish hands the last candidate to the check, as `interactive_finish` does.
    let mut workflow = store::workflow(id).await.unwrap().unwrap();
    let Step::InteractiveIdle {
        candidate: Some(candidate),
        ..
    } = workflow.step
    else {
        panic!("expected a ready candidate")
    };
    workflow.interactive.as_mut().unwrap().finished_commit = Some(candidate.commit.clone());
    workflow.step = Step::Checking {
        handoff: candidate.handoff,
        commit: candidate.commit,
        operation: None,
    };
    store::save(id, &workflow).await.unwrap();
    assert!(run_check(id).await.is_none());
    let verdict = leaving(id, &sha(4), 2).await;
    review(id, "review-1", &verdict).await;
    assert!(flagged(id).await.is_none());
    checked(id, "2", &sha(5)).await;
    let verdict = leaving(id, &sha(5), 2).await;
    review(id, "review-2", &verdict).await;
    assert_review_limit(flagged(id).await, &["2 → 2"]);
}

/// The saved workflow's repair counters.
async fn failure_counters(task: i64) -> (u8, u8, Option<Commit>) {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    (
        workflow.check_failures,
        workflow.same_failed_commit_streak,
        workflow.last_failed_check_commit,
    )
}

/// A `Fix red CI` fix-up that delivers its base commit again is refused twice and ends in `check_failed`. `task:start`
/// then queues one implementer turn with the refusal, its counters reset, instead of checking the same commit again.
#[laravel::test(app = app)]
async fn task_start_after_a_refused_fixup_sends_a_new_implementer_turn(_app: Application) {
    let group = group_task().await;
    let base = sha(0xa);
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.feedback_base = Some(base.clone());
    store::save(group.id, &workflow).await.unwrap();
    for n in 1..=2 {
        deliver(group.id, &format!("deliver-{n}"), &base).await;
        run_check(group.id).await.expect("the delivery is refused");
    }
    assert_eq!(flagged(group.id).await.unwrap().0, "check_failed");
    assert!(pending_check(group.id).await.unwrap().is_some());

    assert!(start(group.id).await);
    assert!(pending_check(group.id).await.unwrap().is_none());
    let prompt = implementer_prompt(group.id).await;
    assert!(
        prompt.contains("The fix-up must deliver a new commit."),
        "{prompt}"
    );
    assert!(prompt.contains(base.as_str()), "{prompt}");
    assert!(
        prompt.contains("Inspect HEAD in the task instance"),
        "{prompt}"
    );
    assert_eq!(failure_counters(group.id).await, (0, 0, None));
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert_eq!(workflow.feedback_base, Some(base));
    assert_eq!(recovery_of(group.id).await, Recovery::Dispatch);
}

/// A check that failed twice on the same commit used up its repair budget. `task:start` queues one implementer turn
/// with the failure, its counters reset, instead of checking the same commit again.
#[laravel::test(app = app)]
async fn task_start_after_an_exhausted_repair_streak_sends_a_new_implementer_turn(
    _app: Application,
) {
    let group = group_task().await;
    let a = sha(0xa);
    for n in 1..=2 {
        deliver(group.id, &format!("deliver-{n}"), &a).await;
        let pending = pending_check(group.id).await.unwrap().unwrap();
        let failed = Ok(Checked {
            objective_results: vec![],
            project_exit_code: None,
            deliverables: Vec::new(),
            exit_code: 1,
            output: "tests failed".into(),
            report: None,
        });
        settle_check(
            group.id,
            pending.handoff_id,
            pending.commit,
            COMMAND_RUN,
            failed,
        )
        .await
        .unwrap()
        .expect("check failed");
    }
    let (reason, message) = flagged(group.id).await.unwrap();
    assert_eq!(reason, "check_failed");
    assert_eq!(failure_counters(group.id).await.1, 2);

    assert!(start(group.id).await);
    assert!(pending_check(group.id).await.unwrap().is_none());
    let prompt = implementer_prompt(group.id).await;
    assert!(prompt.contains(&message), "{prompt}");
    assert!(
        prompt.contains("fix the failure or ensure it holds a new verified commit"),
        "{prompt}"
    );
    assert_eq!(failure_counters(group.id).await, (0, 0, None));
    assert_eq!(recovery_of(group.id).await, Recovery::Dispatch);
}

/// A check that could not run, with no repair attempts spent, is not the implementer's to fix: `task:start` changes
/// nothing and leaves the pending check for `check::start` to run again.
#[laravel::test(app = app)]
async fn task_start_after_a_check_that_could_not_run_checks_again(_app: Application) {
    let group = group_task().await;
    let a = sha(0xa);
    deliver(group.id, "deliver-1", &a).await;
    let pending = pending_check(group.id).await.unwrap().unwrap();
    let unavailable = Err(Refusal::new(
        422,
        "instance.check_candidate_unavailable",
        "The application folder is missing.",
    ));
    settle_check(
        group.id,
        pending.handoff_id,
        pending.commit,
        COMMAND_RUN,
        unavailable,
    )
    .await
    .unwrap()
    .expect("the check could not run");
    assert_eq!(flagged(group.id).await.unwrap().0, "check_failed");
    assert_eq!(failure_counters(group.id).await, (0, 0, None));

    assert!(!start(group.id).await);
    let pending = pending_check(group.id)
        .await
        .unwrap()
        .expect("still checking");
    assert_eq!(pending.commit, a);
    assert_eq!(pending.operation, None);
}

/// The queued reviewer turn: its agent, candidate and prompt.
pub(super) async fn reviewer_turn(task: i64) -> (i64, Commit, String) {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        id,
        candidate: Some(candidate),
        turn: Turn::Pending {
            prompt: Some(prompt),
            ..
        },
        ..
    }) = workflow.step
    else {
        panic!("expected a queued reviewer turn, found {:?}", workflow.step)
    };
    assert_eq!(store::agent(id).await.unwrap().role, Role::Reviewer);
    (id, candidate, prompt)
}

async fn assert_kept_check(task: i64, prompt: &str, commit: &Commit) {
    let handoff = tasks_store::sql(
        "SELECT max(id) FROM task_handoffs WHERE task_id = ?1 AND kind = 'delivery' AND commit_sha = ?2",
    )
    .unwrap()
    .bind(task)
    .bind(commit.as_str())
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    assert_eq!(prompt.matches("Project policy v1").count(), 1);
    assert!(!prompt.contains("Write a delivery receipt"));
    let observed = format!(
        "- Verified check observations (from the Hub, for delivery handoff {handoff} of {}):",
        commit.as_str()
    );
    assert_eq!(prompt.matches(&observed).count(), 1, "{prompt}");
    assert_eq!(
        prompt.matches("- Verified check observations").count(),
        1,
        "{prompt}"
    );
    for expected in [
        "  - Status: passed, exit code 0",
        "  - Report: none.",
        "  - Output: not kept",
        "Write a review receipt",
        "instead of re-running passing checks",
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
}

/// The candidate is delivered and checked; the reviewer's turn is next.
pub(super) async fn checked(task: i64, n: &str, commit: &Commit) {
    deliver(task, &format!("deliver-{n}"), commit).await;
    assert!(
        run_check(task).await.is_none(),
        "round {n}: the check passes"
    );
}
#[laravel::test(app = app)]
async fn task_review_boundary_recovery_fences_unrestricted_reviewer(_app: Application) {
    let task = group_task().await.id;
    checked(task, "1", &sha(1)).await;
    let (reviewer, _) = accept(task, "unrestricted", Role::Reviewer, "").await;
    store::accept(
        reviewer,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "old".into(),
            run_id: "unrestricted".into(),
        },
    )
    .await
    .unwrap();
    assert!(start(task).await);
    let (_, commit, prompt) = reviewer_turn(task).await;
    assert_eq!(commit, sha(1));
    assert_kept_check(task, &prompt, &commit).await;
    assert!(!start(task).await);
    let old =
        super::tests::observation("old", "late", super::tests::settled("unrestricted", &[]).0);
    assert!(!buffer_pending_observation(task, &old).await.unwrap());
    assert!(
        prepare(task, &old, SettleReceipts::Read(&Vec::new()))
            .await
            .unwrap()
            .is_none()
    );
}

async fn publish_checked(task: i64, n: u8) -> Commit {
    let head = sha(n);
    checked(task, &n.to_string(), &head).await;
    publish(task, &head).await;
    head
}

/// Publishes the checked candidate `head` as the managed draft.
pub(super) async fn publish(task: i64, head: &Commit) {
    assert!(should_publish(task).await.unwrap());
    let pr = publication(task).await.unwrap().unwrap();
    assert!(pr.draft);
    assert_eq!(&pr.commit, head);
    assert!(!dispatch_pending(task).await.unwrap());
    publish::published(
        task,
        &orbit_extension::TaskPullRequest {
            number: 42,
            url: "https://github.com/acme/shop/pull/42".into(),
            commit: head.clone(),
        },
    )
    .await
    .unwrap();
    assert!(!should_publish(task).await.unwrap());
}

#[laravel::test(app = super::wake_tests::app)]
async fn task_objective_hosted_review_waits_for_exact_evidence_even_when_red(_app: Application) {
    let mut group = group_task().await;
    group.objectives.as_mut().unwrap()[0].requires_hosted_ci = true;
    tasks_store::save(&group, Utc::now()).await.unwrap();
    let task = group.id;
    let head = publish_checked(task, 1).await;
    observe_ci(task, &sha(2), CiOutcome::Green, Some("stale"))
        .await
        .unwrap();
    observe_ci(task, &head, CiOutcome::Red, None).await.unwrap();
    assert!(!dispatch_pending(task).await.unwrap());
    for _ in 0..2 {
        observe_ci(task, &head, CiOutcome::Red, Some("tests failed in job 42"))
            .await
            .unwrap();
    }
    let prompt = reviewer_turn(task).await.2;
    assert_eq!(prompt.matches("tests failed in job 42").count(), 1);
    assert!(!prompt.contains("stale"));
    assert!(dispatch_pending(task).await.unwrap());
    review(task, "red", &approval_of(&head)).await;
    assert!(join(task, &head, Some("tests failed")).await.unwrap());
    let next = publish_checked(task, 2).await;
    assert!(!dispatch_pending(task).await.unwrap());
    observe_ci(
        task,
        &next,
        CiOutcome::Green,
        Some("tests passed in job 43"),
    )
    .await
    .unwrap();
    review(task, "green", &approval_of(&next)).await;
    assert!(join(task, &next, None).await.unwrap());
    assert!(flagged(task).await.is_none());
    assert_eq!(approved_review(task).await.unwrap().unwrap().commit, next);
}

#[laravel::test(app = super::wake_tests::app)]
async fn draft_rejection_returns_findings_immediately_and_ignores_late_ci(_app: Application) {
    let task = group_task().await.id;
    for n in 1..=3 {
        let head = publish_checked(task, n).await;
        if n == 2 {
            observe_ci(task, &head, CiOutcome::Green, None)
                .await
                .unwrap();
        }
        let verdict = leaving(task, &head, [2, 1, 1][usize::from(n) - 1]).await;
        review(task, &format!("review-{n}"), &verdict).await;
        // The live refresh found no conflict. A duplicate cannot consume the verdict again.
        assert!(!dispatch_pending(task).await.unwrap());
        let extra_ci = (n == 1).then_some("CI failed on the published head: unit_test failed");
        assert_eq!(
            tasks::transaction(return_findings(task, &head, extra_ci))
                .await
                .unwrap(),
            n < 3
        );
        assert!(
            !tasks::transaction(return_findings(task, &head, extra_ci))
                .await
                .unwrap()
        );
        let repair = store::workflow(task).await.unwrap().unwrap();
        assert!(repair.review.draft.is_none() && repair.review.delivery.is_none());
        assert_eq!(repair.review.rejected.as_ref(), Some(&head));
        assert_eq!(repair.review.history.completed(), usize::from(n));
        let prompt = implementer_prompt(task).await;
        assert!(prompt.contains("F1 [regression]"));
        assert_eq!(prompt.contains("unit_test failed"), n == 1);
        assert_eq!(dispatch_pending(task).await.unwrap(), n < 3);

        for (outcome, brief) in [
            (CiOutcome::Green, None),
            (CiOutcome::Red, Some("late failure")),
        ] {
            observe_ci(task, &head, outcome, None).await.unwrap();
            assert!(!join(task, &head, brief).await.unwrap());
        }
        assert_eq!(
            json!(store::workflow(task).await.unwrap().unwrap()),
            json!(repair)
        );
        if n < 3 {
            assert!(flagged(task).await.is_none());
        }
    }
    assert_review_limit(flagged(task).await, &["2 → 1 → 1", "F1 [regression]"]);
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 0);
}

#[laravel::test(app = super::wake_tests::app)]
async fn publication_tests_join_both_orders_once_and_stop_after_two_repairs(_app: Application) {
    let task = group_task().await.id;
    for n in 1..=3 {
        let head = publish_checked(task, n).await;
        assert!(dispatch_pending(task).await.unwrap());
        let red = Some("CI regression");
        if n == 2 {
            review(task, "approval", &approval_of(&head)).await;
            assert!(approved_review(task).await.unwrap().is_none());
            assert!(!dispatch_pending(task).await.unwrap());
            assert!(!join(task, &head, None).await.unwrap());
            observe_ci(task, &head, CiOutcome::Red, None).await.unwrap();
        } else {
            observe_ci(task, &head, CiOutcome::Red, None).await.unwrap();
            assert!(!join(task, &head, red).await.unwrap());
            review(
                task,
                &format!("review-{n}"),
                &changes_on(&head, "missing validation"),
            )
            .await;
        }
        assert!(!join(task, &sha(99), red).await.unwrap());
        assert_eq!(join(task, &head, red).await.unwrap(), n < 3);
        assert!(!join(task, &head, red).await.unwrap());
        if n < 3 {
            let prompt = implementer_prompt(task).await;
            assert!(prompt.contains("CI regression"));
            assert_eq!(prompt.contains("missing validation"), n != 2);
        }
    }
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 2);
    let (reason, findings) = flagged(task).await.unwrap();
    assert_eq!(reason, "review_limit");
    assert!(
        findings.contains("missing validation")
            && findings.contains("CI regression")
            && findings.contains("Use task:start")
    );
    assert!(!dispatch_pending(task).await.unwrap());
    assert!(approved_review(task).await.unwrap().is_none());
    // An explicit task:start releases the held CI repair round instead of deadlocking.
    assert!(prepare_start(task).await.unwrap());
    assert!(dispatch_pending(task).await.unwrap());
    let resumed_prompt = implementer_prompt(task).await;
    assert!(
        resumed_prompt.contains("CI regression") && resumed_prompt.contains("missing validation")
    );
}

#[laravel::test(app = super::wake_tests::app)]
async fn post_publish_red_ci_limit_holds_a_repair_turn_that_task_start_resumes(_app: Application) {
    let task = group_task().await.id;
    let head1 = sha(1);
    let head2 = sha(2);
    let head3 = sha(3);
    checked(task, "delivery-1", &head1).await;
    review(task, "review-1", &approval_of(&head1)).await;
    let red = |head: &Commit, body: &str| GitHubFeedback {
        repository: "acme/shop".into(),
        source: FeedbackSource::Checks(head.clone()),
        reviewer: 0,
        url: "https://github.com/acme/shop/actions/runs/1".into(),
        body: body.into(),
        location: None,
        commit: Some(head.clone()),
    };
    // Two automated post-publish red CI rounds run normally.
    assert_eq!(
        record_feedback(task, red(&head1, "Merge queue failure 1"))
            .await
            .unwrap(),
        FeedbackAdmission::Recorded
    );
    checked(task, "delivery-2", &head2).await;
    review(task, "review-2", &approval_of(&head2)).await;
    assert_eq!(
        record_feedback(task, red(&head2, "Merge queue failure 2"))
            .await
            .unwrap(),
        FeedbackAdmission::Recorded
    );
    checked(task, "delivery-3", &head3).await;
    review(task, "review-3", &approval_of(&head3)).await;
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 2);

    // Third post-publish red CI hits POST_PUBLISH_LIMIT, flags review_limit, persists the fix-up
    // row, and queues a held fixup turn so follow-up repairs and conflict checks keep the brief.
    let third_source = FeedbackSource::Checks(head3.clone()).key();
    assert_eq!(
        record_feedback(task, red(&head3, "Merge queue failure 3"))
            .await
            .unwrap(),
        FeedbackAdmission::Ignored
    );
    assert_eq!(feedback::red_rounds(task).await.unwrap(), 3);
    assert!(
        feedback::request(task, &third_source)
            .await
            .unwrap()
            .is_some_and(|brief| brief.contains("Merge queue failure 3"))
    );
    assert!(
        !feedback::holds_conflict(task, Some(&third_source))
            .await
            .unwrap()
    );
    let (reason, findings) = flagged(task).await.unwrap();
    assert_eq!(reason, "review_limit");
    assert!(findings.contains("Merge queue failure 3") && findings.contains("Use task:start"));
    assert!(!dispatch_pending(task).await.unwrap());
    assert!(approved_review(task).await.unwrap().is_none());

    // An explicit task:start releases the held post-publish repair round instead of stranding the task.
    assert!(prepare_start(task).await.unwrap());
    assert!(dispatch_pending(task).await.unwrap());
    assert!(
        implementer_prompt(task)
            .await
            .contains("Merge queue failure 3")
    );
}

#[laravel::test(app = app)]
async fn historical_blocked_receipt_is_visible_but_cannot_approve_or_be_written(_app: Application) {
    let task = group_task().await.id;
    let head = sha(1);
    checked(task, "delivery", &head).await;
    review(task, "old", &approval_of(&head)).await;
    let old = json!({"verdict":"blocked","commit":head.as_str(),"reason":"Awaiting prior CI"});
    assert!(serde_json::from_value::<Review>(old.clone()).is_err());
    tasks_store::sql("UPDATE task_handoffs SET receipt=?2 WHERE task_id=?1 AND kind='review'")
        .unwrap()
        .bind(task)
        .bind(old.to_string())
        .statement()
        .await
        .unwrap();
    tasks_store::sql(
        "UPDATE tasks SET attention_reason='review_blocked', attention_since=?2 WHERE id=?1",
    )
    .unwrap()
    .bind(task)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    tasks_store::sql("UPDATE task_agents SET attention_reason='review_blocked' WHERE task_id=?1 AND role='reviewer'")
        .unwrap().bind(task).statement().await.unwrap();
    assert_eq!(flagged(task).await.unwrap().0, "turn_failed");
    assert_eq!(
        tasks::show(task).await.unwrap()["attention"]["reason"],
        "turn_failed"
    );
    let agents = list(task).await.unwrap();
    let reviewer = agents
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["role"] == "reviewer")
        .unwrap();
    assert_eq!(reviewer["attention_reason"], "turn_failed");
    assert_eq!(
        crate::evidence::of(task, None).await.unwrap()["reviews"][0]["verdict"],
        "blocked"
    );
    assert!(crate::merge::approval(task, &head).await.unwrap().is_none());
}

#[laravel::test(app = super::wake_tests::app)]
async fn green_rerun_recovers_approved_draft_from_check_failed_and_guards_findings_and_live_turns(
    _app: Application,
) {
    let task = group_task().await.id;
    let head = publish_checked(task, 1).await;
    // Independent review approves `head`, then flaky CI fails and `join` starts a repair round.
    review(task, "rev-1", &approval_of(&head)).await;
    observe_ci(task, &head, CiOutcome::Red, None).await.unwrap();
    assert!(
        crate::tasks::transaction(join(task, &head, Some("macOS CEF flake")))
            .await
            .unwrap()
    );

    // While an implementer turn is actively running in Conn, recovery must not race with it.
    let live_turn = accept(task, "run-live", Role::Implementer, "").await;
    let live = red_ci_recovery(task).await.unwrap().unwrap();
    assert_eq!(live.head, head);
    assert!(live.allows_draft);
    assert!(!live.recoverable);
    assert!(
        !crate::tasks::transaction(recover_green_rerun(task, &head, PullDraftState::Draft))
            .await
            .unwrap()
    );

    // Implementer re-delivers the exact same `head` twice without advancing HEAD -> `check_failed`
    // (`Step::Checking { commit: head, operation: None }`), matching the live #1241 deadlock.
    observe_receipt(task, &live_turn, "run-live", &delivery_of(&head)).await;
    assert!(run_check(task).await.is_some());
    deliver(task, "run-live-2", &head).await;
    assert!(run_check(task).await.is_some());
    assert_eq!(flagged(task).await.unwrap().0, "check_failed");
    tasks_store::sql(
        "UPDATE tasks SET admission_refusal = 'tasks.pr_merge.not_ready' WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .statement()
    .await
    .unwrap();

    // Once CI reruns green on `head`, recovery clears `check_failed` & stale refusal, restores
    // `Step::Approved(head)` / `waiting_for_review`, and re-arms the draft for Ready promotion.
    let ready = red_ci_recovery(task).await.unwrap().unwrap();
    assert!(ready.recoverable && ready.allows_draft);
    assert!(
        crate::tasks::transaction(recover_green_rerun(task, &head, PullDraftState::Draft))
            .await
            .unwrap()
    );
    let restored = store::workflow(task).await.unwrap().unwrap();
    assert!(matches!(restored.step, Step::Approved(ref c) if c == &head));
    let draft = restored
        .review
        .draft
        .expect("draft restored for Ready promotion");
    assert_eq!(draft.head, head);
    assert_eq!(draft.ci, Some(CiOutcome::Green));
    assert!(draft.reviewed && !draft.ready);
    let row = tasks::find(task).await.unwrap();
    assert_eq!(row.status, "waiting_for_review");
    assert!(row.attention.is_none());
    assert!(row.admission_refusal.is_none());
}

#[laravel::test(app = super::wake_tests::app)]
async fn green_rerun_never_bypasses_reviewer_findings(_app: Application) {
    // A draft rejected by reviewer findings + red CI is NEVER eligible for green-rerun recovery.
    let task = group_task().await.id;
    let head = publish_checked(task, 2).await;
    observe_ci(task, &head, CiOutcome::Red, None).await.unwrap();
    review(task, "rev-2", &changes_on(&head, "Fix bug")).await;
    assert!(
        crate::tasks::transaction(join(task, &head, Some("CI red too")))
            .await
            .unwrap()
    );
    assert!(red_ci_recovery(task).await.unwrap().is_none());
    assert!(
        !crate::tasks::transaction(recover_green_rerun(task, &head, PullDraftState::Draft))
            .await
            .unwrap()
    );
}

#[laravel::test(app = super::wake_tests::app)]
async fn green_rerun_recovers_ready_pr_at_limit_and_respects_human_redraft(_app: Application) {
    // A Ready PR held at POST_PUBLISH_LIMIT (`review.restore == Some(head)`) recovers when still Ready
    // (`is_draft = false`), but refuses recovery if a human converted it back to draft (`is_draft = true`).
    let ready_task = group_task().await.id;
    let head3 = publish_checked(ready_task, 3).await;
    review(ready_task, "rev-3", &approval_of(&head3)).await;
    observe_ci(ready_task, &head3, CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(
        crate::tasks::transaction(join(ready_task, &head3, None))
            .await
            .unwrap()
    );
    ready(ready_task, &head3).await.unwrap();
    for old in [sha(4), sha(5)] {
        let key = FeedbackSource::Checks(old).key();
        feedback::append(ready_task, &key, "prior red")
            .await
            .unwrap();
        feedback::complete(ready_task, &key).await.unwrap();
    }
    assert_eq!(
        record_feedback(
            ready_task,
            GitHubFeedback {
                url: "https://github.com/o/r/pull/63/checks".into(),
                repository: "o/r".into(),
                source: FeedbackSource::Checks(head3.clone()),
                reviewer: 0,
                body: "flake".into(),
                location: None,
                commit: Some(head3.clone()),
            },
        )
        .await
        .unwrap(),
        FeedbackAdmission::Ignored
    );
    let rec = red_ci_recovery(ready_task).await.unwrap().unwrap();
    assert!(rec.recoverable);
    assert!(
        !rec.allows_draft,
        "human redraft must be respected while review.restore is still set"
    );
    assert!(
        !crate::tasks::transaction(recover_green_rerun(
            ready_task,
            &head3,
            PullDraftState::Draft
        ))
        .await
        .unwrap()
    );
    assert!(
        crate::tasks::transaction(recover_green_rerun(
            ready_task,
            &head3,
            PullDraftState::Ready
        ))
        .await
        .unwrap()
    );
    let restored = store::workflow(ready_task).await.unwrap().unwrap();
    assert!(matches!(restored.step, Step::Approved(ref c) if c == &head3));
    assert!(tasks::find(ready_task).await.unwrap().attention.is_none());
    assert!(!feedback::pending(ready_task).await.unwrap());
}

const CI_FIX_RULE: &str = "- Post-approval CI fix:";

/// An automated task with an Instance and its first implementer turn queued.
pub(super) async fn dispatchable() -> i64 {
    let group = super::wake_tests::task_with_instance().await;
    let initial = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    group.id
}

/// Sends the queued reviewer turn and returns the `repair` base bound to its handoff.
async fn sent_repair(
    fake: &super::wake_tests::Fake,
    host: &Arc<dyn Host>,
    task: i64,
) -> Option<Commit> {
    let before = fake.review_scopes.lock().unwrap().len();
    resume(host, task).await.unwrap();
    let scopes = fake.review_scopes.lock().unwrap();
    assert_eq!(scopes.len(), before + 1, "one review is sent");
    scopes.last().unwrap().repair.clone()
}

/// The reviewer answers the turn the Host already sent with `verdict`.
pub(super) async fn answer(task: i64, verdict: &Value) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected an active reviewer")
    };
    let Turn::Accepted { run_id, .. } = &active.turn else {
        panic!("expected a sent turn")
    };
    let run = run_id.clone();
    // `observe_receipt` names the receipt after the run.
    remember(&mut active.handoffs, &run);
    let conversation = store::agent(active.id).await.unwrap().conversation_id;
    let turn = (active.id, conversation.unwrap());
    store::save(task, &workflow).await.unwrap();
    observe_receipt(task, &turn, &run, verdict).await;
}

/// Red CI on an approved draft: the next review is scoped to the approved head, and keeps that scope when it is
/// rebuilt after publication. A rejection of the fix returns to the ordinary re-review.
#[laravel::test(app = super::wake_tests::app)]
async fn ci_fix_on_an_approved_draft_is_reviewed_from_the_approved_head(_app: Application) {
    let task = dispatchable().await;
    let fake = super::wake_tests::fake("awake").await;
    let host = fake.host();
    let approved = sha(1);
    checked(task, "1", &approved).await;
    let (_, _, first) = reviewer_turn(task).await;
    assert!(!first.contains(CI_FIX_RULE) && !first.contains("Repair diff:"));
    publish(task, &approved).await;
    review(task, "review-1", &approval_of(&approved)).await;
    observe_ci(task, &approved, CiOutcome::Red, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(task, &approved, Some("unit_test failed")))
            .await
            .unwrap()
    );

    let fix = sha(2);
    let scoped = format!("- Repair diff: {}..{}\n", approved.as_str(), fix.as_str());
    checked(task, "2", &fix).await;
    let (reviewer, _, prompt) = reviewer_turn(task).await;
    for expected in [CI_FIX_RULE, &scoped, "unit_test failed"] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
    assert!(!prompt.contains("- Repair review:"), "{prompt}");
    publish(task, &fix).await;

    // A reviewer turn rebuilt after publication reads the same scope from the saved round.
    accept(task, "unrestricted", Role::Reviewer, "").await;
    store::accept(
        reviewer,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "old".into(),
            run_id: "unrestricted".into(),
        },
    )
    .await
    .unwrap();
    assert!(start(task).await);
    let (_, _, rebuilt) = reviewer_turn(task).await;
    for expected in [CI_FIX_RULE, &scoped, "unit_test failed"] {
        assert!(rebuilt.contains(expected), "{expected}\n{rebuilt}");
    }
    assert_eq!(sent_repair(&fake, &host, task).await, Some(approved));

    answer(task, &changes_on(&fix, "The test is skipped.")).await;
    assert!(
        tasks::transaction(return_findings(task, &fix, None))
            .await
            .unwrap()
    );
    checked(task, "3", &sha(3)).await;
    let (_, _, rereview) = reviewer_turn(task).await;
    assert!(!rereview.contains(CI_FIX_RULE), "{rereview}");
    for expected in [
        "- Repair review:",
        "The test is skipped.",
        &format!("- Repair diff: {}..{}\n", fix.as_str(), sha(3).as_str()),
    ] {
        assert!(rereview.contains(expected), "{expected}\n{rereview}");
    }
    publish(task, &sha(3)).await;
    assert_eq!(sent_repair(&fake, &host, task).await, Some(fix));
}

/// Red CI on a Ready pull request scopes its fix-up round; a requested change after approval stays unscoped until its
/// own head is approved.
#[laravel::test(app = super::wake_tests::app)]
async fn a_correction_after_approval_keeps_its_scope_and_a_ci_fixup_does_not(_app: Application) {
    let task = dispatchable().await;
    let fake = super::wake_tests::fake("awake").await;
    let host = fake.host();
    let feedback = |source: FeedbackSource, body: &str| GitHubFeedback {
        repository: "acme/shop".into(),
        source,
        reviewer: 0,
        url: "https://github.com/acme/shop/pull/42".into(),
        body: body.into(),
        location: None,
        commit: None,
    };
    let approve = async |n: u8| {
        let head = sha(n);
        answer(task, &approval_of(&head)).await;
        observe_ci(task, &head, CiOutcome::Green, None)
            .await
            .unwrap();
        assert!(
            tasks::transaction(join(task, &head, None)).await.unwrap(),
            "{n} is approved"
        );
    };
    checked(task, "1", &sha(1)).await;
    publish(task, &sha(1)).await;
    assert_eq!(sent_repair(&fake, &host, task).await, None);
    approve(1).await;

    let red = feedback(FeedbackSource::Checks(sha(1)), "merge group failed");
    assert_eq!(
        record_feedback(task, red).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    checked(task, "2", &sha(2)).await;
    let (_, _, prompt) = reviewer_turn(task).await;
    for expected in [
        CI_FIX_RULE,
        &format!("- Repair diff: {}..{}\n", sha(1).as_str(), sha(2).as_str()),
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
    assert_eq!(prompt.matches("merge group failed").count(), 1, "{prompt}");
    publish(task, &sha(2)).await;
    assert_eq!(sent_repair(&fake, &host, task).await, Some(sha(1)));
    approve(2).await;

    let change = feedback(FeedbackSource::Review(5), "Handle an empty cart.");
    assert_eq!(
        record_feedback(task, change).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    checked(task, "3", &sha(3)).await;
    let (_, _, correction) = reviewer_turn(task).await;
    assert!(correction.contains("Handle an empty cart."), "{correction}");
    assert!(
        !correction.contains(CI_FIX_RULE) && !correction.contains("Repair diff:"),
        "{correction}"
    );
    publish(task, &sha(3)).await;
    assert_eq!(sent_repair(&fake, &host, task).await, None);

    // The approved correction turns red: only its CI fix is scoped, and the request stays in view.
    answer(task, &approval_of(&sha(3))).await;
    observe_ci(task, &sha(3), CiOutcome::Red, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(task, &sha(3), Some("lint failed")))
            .await
            .unwrap()
    );
    checked(task, "4", &sha(4)).await;
    let (_, _, prompt) = reviewer_turn(task).await;
    for expected in [
        CI_FIX_RULE,
        "Handle an empty cart.",
        "lint failed",
        &format!("- Repair diff: {}..{}\n", sha(3).as_str(), sha(4).as_str()),
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
}
