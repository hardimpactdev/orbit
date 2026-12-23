//! A `blocked` review: the reviewer could not verify the candidate. The task keeps the candidate, counts no review
//! round, sends nothing to the implementer, and holds the reviewer's next turn with `review_blocked` until `task:start`
//! reviews the same commit again, with the operator's evidence when given.

use laravel::Application;
use orbit_extension::task_merge::TaskReviews as _;

use super::review_guard_tests::{
    approval_of, changes_on, deliver, flagged, group_task, review, round, run_check, sha, start,
};
use super::tests::{accept, app, observe_receipt, recovery_of};
use super::*;

/// `task:start` with the operator's `evidence`, as its body names it.
async fn start_with(task: i64, evidence: &str) -> bool {
    tasks::transaction(async { prepare_start(task, Some(evidence)).await })
        .await
        .unwrap()
}

pub(super) fn blocked_on(commit: &Commit, capability: &str) -> Value {
    json!({
        "verdict": "blocked",
        "commit": commit.as_str(),
        "capability": capability,
        "reason": "The task instance has no Gateway API token.",
        "required_evidence": ["Run swamp proof-verify task/start", "cargo test -p orbit-gateway --bins api::tasks"],
    })
}

/// The blocked review handoffs recorded for `commit`.
async fn blocked_handoffs(task: i64, commit: &Commit) -> i64 {
    tasks_store::sql(
        "SELECT count(*) FROM task_handoffs WHERE task_id = ?1 AND kind = 'review' AND commit_sha = ?2
           AND json_extract(receipt, '$.verdict') = 'blocked'",
    )
    .unwrap()
    .bind(task)
    .bind(commit.as_str())
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap()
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

fn assert_review_blocked(flag: Option<(String, String)>, commit: &Commit, capability: &str) {
    let (reason, message) = flag.expect("the task needs attention");
    assert_eq!(reason, "review_blocked");
    for part in [
        commit.as_str(),
        capability,
        "The task instance has no Gateway API token.",
        "Run swamp proof-verify task/start",
        "cargo test -p orbit-gateway --bins api::tasks",
        "task:start",
    ] {
        assert!(message.contains(part), "{part}: {message}");
    }
}

/// `prompt` states the kept check of `commit`'s own latest delivery in this work, never an earlier commit's, and no
/// output, which is never kept.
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
        "- Verified check observations (from the Gateway, for delivery handoff {handoff} of {}):",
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
async fn checked(task: i64, n: &str, commit: &Commit) {
    deliver(task, &format!("deliver-{n}"), commit).await;
    assert!(
        run_check(task).await.is_none(),
        "round {n}: the check passes"
    );
}

#[laravel::test(app = app)]
async fn a_blocked_review_keeps_the_candidate_and_counts_no_round(_app: Application) {
    let group = group_task().await;
    round(group.id, "1", &sha(1), &changes_on(&sha(1), "First.")).await;
    checked(group.id, "2", &sha(2)).await;
    let (reviewer, ..) = reviewer_turn(group.id).await;
    review(group.id, "review-2", &blocked_on(&sha(2), "gateway_api")).await;

    assert_review_blocked(flagged(group.id).await, &sha(2), "gateway_api");
    // The handoff is recorded, and the same reviewer's next turn on the same candidate waits for task:start.
    assert_eq!(blocked_handoffs(group.id, &sha(2)).await, 1);
    let (agent, candidate, prompt) = reviewer_turn(group.id).await;
    assert_eq!((agent, candidate), (reviewer, sha(2)));
    assert!(prompt.contains("gateway_api"), "{prompt}");
    assert_kept_check(group.id, &prompt, &sha(2)).await;
    assert!(
        prompt.contains(&format!(
            "Independently review checked commit {}",
            sha(2).as_str()
        )),
        "{prompt}"
    );
    assert_eq!(store::agent(agent).await.unwrap().state, "idle");
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    // The one held turn of the review round guard, with no event that would send it.
    assert!(workflow.review.held);
    assert!(matches!(
        workflow.step,
        Step::Agent(ActiveAgent {
            turn: Turn::Pending { event_id: None, .. },
            ..
        })
    ));
    // No round is counted: the rejected commit and the count are the first change request's.
    assert_eq!(workflow.review.count, 1);
    assert_eq!(workflow.review.rejected, Some(sha(1)));
    // Its task instance may park while it waits.
    assert!(is_parkable_attention_reason(AttentionReason::ReviewBlocked));
    assert!(needs_park_after_attention(group.id).await.unwrap());
    assert!(pending_check(group.id).await.unwrap().is_none());
    assert_eq!(tasks::find(group.id).await.unwrap().status, "reviewing");
    // A restart sends nothing, and nothing passes an approval gate.
    assert_eq!(recovery_of(group.id).await, Recovery::None);
    assert!(held_approval(group.id).await.unwrap().is_none());
    assert!(approved_review(group.id).await.unwrap().is_none());
    assert!(
        !crate::merge::Reviews
            .approved(group.id, &sha(2))
            .await
            .unwrap()
    );
}

#[laravel::test(app = app)]
async fn task_start_reviews_the_blocked_candidate_again(_app: Application) {
    let group = group_task().await;
    checked(group.id, "1", &sha(1)).await;
    review(
        group.id,
        "review-1",
        &blocked_on(&sha(1), "swamp_proof_verify"),
    )
    .await;
    assert_review_blocked(flagged(group.id).await, &sha(1), "swamp_proof_verify");

    assert!(start_with(group.id, "proof-verify task/start passed.").await);
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert!(!workflow.review.held);
    let (agent, candidate, prompt) = reviewer_turn(group.id).await;
    assert_eq!(candidate, sha(1));
    assert!(
        prompt.ends_with(&format!(
            "Evidence the operator supplied for commit {}, for what blocked the last review:\nproof-verify task/start passed.",
            sha(1).as_str()
        )),
        "{prompt}"
    );
    assert_eq!(store::agent(agent).await.unwrap().state, "working");
    // The released turn goes out like any queued turn; no implementer turn and no check come first.
    assert_eq!(recovery_of(group.id).await, Recovery::Dispatch);
    assert!(pending_check(group.id).await.unwrap().is_none());
    let turn = accept(
        group.id,
        "review-1-again",
        Role::Reviewer,
        "swamp_proof_verify",
    )
    .await;
    tasks_store::clear(group.id, Utc::now()).await.unwrap();
    observe_receipt(group.id, &turn, "review-1-again", &approval_of(&sha(1))).await;

    assert!(flagged(group.id).await.is_none());
    assert_eq!(
        tasks::find(group.id).await.unwrap().status,
        "waiting_for_review"
    );
    assert!(matches!(
        store::workflow(group.id).await.unwrap().unwrap().step,
        Step::Approved(commit) if commit == sha(1)
    ));
    assert_eq!(
        approved_review(group.id).await.unwrap().unwrap().commit,
        sha(1)
    );
    assert!(
        crate::merge::Reviews
            .approved(group.id, &sha(1))
            .await
            .unwrap()
    );
}

/// Three blocked reviews, then real verdicts: only change requests count toward the limit.
#[laravel::test(app = app)]
async fn blocked_reviews_never_reach_the_review_limit(_app: Application) {
    let group = group_task().await;
    checked(group.id, "1", &sha(1)).await;
    for n in 1..=3 {
        review(
            group.id,
            &format!("review-1-{n}"),
            &blocked_on(&sha(1), "macos_runtime"),
        )
        .await;
        assert_review_blocked(flagged(group.id).await, &sha(1), "macos_runtime");
        let workflow = store::workflow(group.id).await.unwrap().unwrap();
        assert_eq!(
            (
                workflow.review.count,
                workflow.review.rejected,
                workflow.review.held
            ),
            (0, None, true),
            "blocked review {n}"
        );
        assert!(start(group.id).await);
    }
    assert_eq!(blocked_handoffs(group.id, &sha(1)).await, 3);

    // The first change request after them is round one, and the second is round two: no review_limit.
    review(group.id, "review-1-4", &changes_on(&sha(1), "One.")).await;
    assert!(flagged(group.id).await.is_none());
    assert_eq!(
        store::workflow(group.id)
            .await
            .unwrap()
            .unwrap()
            .review
            .count,
        1
    );
    round(group.id, "2", &sha(2), &changes_on(&sha(2), "Two.")).await;
    assert!(flagged(group.id).await.is_none());
    assert_eq!(
        store::workflow(group.id)
            .await
            .unwrap()
            .unwrap()
            .review
            .count,
        2
    );
    // A blocked review of the repair keeps the count and its rejected commit's findings in the re-review context.
    checked(group.id, "3", &sha(3)).await;
    review(group.id, "review-3", &blocked_on(&sha(3), "network_access")).await;
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert_eq!(workflow.review.count, 2);
    assert_eq!(workflow.review.rejected, Some(sha(2)));
    let (.., prompt) = reviewer_turn(group.id).await;
    assert!(prompt.contains("Two."), "{prompt}");
    assert!(start(group.id).await);
    review(group.id, "review-3-again", &approval_of(&sha(3))).await;
    assert_eq!(
        tasks::find(group.id).await.unwrap().status,
        "waiting_for_review"
    );
}

/// A blocked review must name the candidate like any review; one of another commit is not accepted.
#[laravel::test(app = app)]
async fn a_blocked_review_of_another_commit_is_refused(_app: Application) {
    let group = group_task().await;
    checked(group.id, "1", &sha(1)).await;
    let turn = accept(group.id, "review-1", Role::Reviewer, "").await;
    let ended = observation(
        &turn.1,
        "finished-review-1",
        super::tests::finished("review-1"),
    );
    assert!(super::tests::apply(group.id, &ended).await);
    let receipt = blocked_on(&sha(9), "gateway_api").to_string();
    let (settle, files) =
        super::tests::settled("review-1", &[("review-1", ReceiptFile::Present(receipt))]);
    let settled = observation(&turn.1, "settled-review-1", settle);
    assert!(super::tests::apply_with(group.id, &settled, &files).await);

    assert_eq!(blocked_handoffs(group.id, &sha(9)).await, 0);
    assert!(flagged(group.id).await.is_none());
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert!(!workflow.review.held);
    let Step::Agent(ActiveAgent {
        candidate: Some(candidate),
        nudged: true,
        turn: Turn::Pending {
            prompt: Some(prompt),
            ..
        },
        ..
    }) = workflow.step
    else {
        panic!("expected the nudge, found {:?}", workflow.step)
    };
    assert_eq!(candidate, sha(1));
    assert!(
        prompt.contains(&format!(
            "it reviews commit {}, but the review must name commit {}",
            sha(9).as_str(),
            sha(1).as_str()
        )),
        "{prompt}"
    );
}

fn observation(thread: &str, id: &str, event: Event) -> Observation {
    super::tests::observation(thread, id, event)
}

/// A conflict round's blocked review keeps the round: its re-review states the merge, and its approval is published.
#[laravel::test(app = app)]
async fn a_conflict_round_resumes_its_blocked_review(_app: Application) {
    let group = group_task().await;
    deliver(group.id, "deliver-1", &sha(1)).await;
    let round = MergeRound {
        head: sha(0xa),
        base: sha(0xb),
        base_branch: "main".into(),
    };
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.merge_round = Some(round.clone());
    store::save(group.id, &workflow).await.unwrap();
    assert!(run_check(group.id).await.is_none());
    review(group.id, "review-1", &blocked_on(&sha(1), "gateway_api")).await;

    assert_review_blocked(flagged(group.id).await, &sha(1), "gateway_api");
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert_eq!(
        workflow.merge_round.as_ref().map(|kept| &kept.head),
        Some(&round.head)
    );
    assert!(workflow.publication_candidate().is_none());
    let (.., prompt) = reviewer_turn(group.id).await;
    assert!(prompt.contains("resolves a merge conflict"), "{prompt}");
    assert_kept_check(group.id, &prompt, &sha(1)).await;

    assert!(start(group.id).await);
    review(group.id, "review-1-again", &approval_of(&sha(1))).await;
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert_eq!(
        workflow.merge_round.as_ref().map(|kept| &kept.base),
        Some(&round.base)
    );
    assert_eq!(workflow.publication_candidate(), Some(&sha(1)));
}

/// A correction round's blocked review keeps the round and its held approval rules.
#[laravel::test(app = app)]
async fn task_review_boundary_dispatch_policy_correction_resumes_its_blocked_review(
    _app: Application,
) {
    let group = group_task().await;
    let request_id = Uuid::now_v7();
    tasks_store::sql(
        "INSERT INTO task_corrections (task_id, round, request_id, review_approval_id, feedback,
             feedback_sha256, prior_candidate_commit, operation_id, created_at)
         VALUES (?1, 1, ?2, 'approval', 'Rename the helper.', 'sha', ?3, ?4, '2026-12-17T00:00:00Z')",
    )
    .unwrap()
    .bind(group.id)
    .bind(request_id.to_string())
    .bind(sha(0xe).as_str())
    .bind(Uuid::now_v7().to_string())
    .statement()
    .await
    .unwrap();
    deliver(group.id, "deliver-1", &sha(1)).await;
    let mut saved =
        serde_json::to_value(store::workflow(group.id).await.unwrap().unwrap()).unwrap();
    saved["correction"] = json!({"round":1,"prior_candidate":sha(0xe),"reviewer_started":false});
    let workflow = Workflow::decode(&saved.to_string()).unwrap();
    assert!(check_waits_to_start(&workflow));
    assert_eq!(workflow.feedback_base, Some(sha(0xe)));
    saved["step"]["Checking"]["operation"] = json!(request_id);
    saved["correction"]["reviewer_started"] = json!(true);
    let running = Workflow::decode(&saved.to_string()).unwrap();
    assert!(running.review.reviewer_started);
    assert!(matches!(running.step,Step::Checking{operation:Some(id),..} if id==request_id));
    store::save(group.id, &workflow).await.unwrap();
    assert!(run_check(group.id).await.is_none());
    let (first_reviewer, ..) = reviewer_turn(group.id).await;
    review(group.id, "review-1", &blocked_on(&sha(1), "gateway_api")).await;

    assert_review_blocked(flagged(group.id).await, &sha(1), "gateway_api");
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert!(workflow.review.reviewer_started);
    assert_eq!(workflow.feedback_source.as_deref(), Some("correction:1"));
    let (reviewer, _, prompt) = reviewer_turn(group.id).await;
    // The same fresh reviewer of the round, not another new conversation.
    assert_eq!(reviewer, first_reviewer);
    assert!(prompt.contains("correction round 1"), "{prompt}");
    assert!(prompt.contains("Rename the helper."), "{prompt}");
    assert_kept_check(group.id, &prompt, &sha(1)).await;

    assert!(start(group.id).await);
    review(group.id, "review-1-again", &approval_of(&sha(1))).await;
    let held = held_approval(group.id).await.unwrap().unwrap();
    assert_eq!(held.commit, sha(1));
}

/// A restart flags a held blocked review again when its flag is gone, and never sends it.
#[laravel::test(app = app)]
async fn a_restart_keeps_a_blocked_review_waiting(_app: Application) {
    let group = group_task().await;
    checked(group.id, "1", &sha(1)).await;
    review(group.id, "review-1", &blocked_on(&sha(1), "gateway_api")).await;
    assert_eq!(recovery_of(group.id).await, Recovery::None);
    tasks_store::clear(group.id, Utc::now()).await.unwrap();
    assert_eq!(
        recovery_of(group.id).await,
        Recovery::Flag {
            operation: None,
            reason: AttentionReason::ReviewBlocked,
            message: REVIEW_BLOCKED_RESUME,
        }
    );
}

#[test]
fn the_blocker_is_bounded_and_one_line_per_field() {
    let evidence: Vec<String> = (0..10).map(|n| format!("check {n}\nnext")).collect();
    let text = blocker(&"x".repeat(500), "why\u{0}", &evidence);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3 + BLOCKED_EVIDENCE_SHOWN + 1, "{text}");
    assert!(lines[0].len() <= "- Missing capability: ".len() + MAX_BLOCKED_CAPABILITY);
    assert_eq!(lines[1], "- Reason: why ");
    assert_eq!(lines[3], "  - check 0 next");
    assert_eq!(*lines.last().unwrap(), "  - (2 more)");
}

#[laravel::test(app=app)]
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
