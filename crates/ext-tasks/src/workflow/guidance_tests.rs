//! `task:start` guidance: it steers one repair round and that round's review, and a start whose implementer turn cannot
//! carry it is refused with nothing changed.

use std::sync::Arc;

use laravel::Application;

use super::review_guard_tests::{
    changes_on, deliver, implementer_prompt, review, round, run_check, sha,
};
use super::wake_tests::{Fake, INSTANCE, NAME, app, fake, task_with_instance, woken};
use super::*;
use crate::lifecycle::{self, Start};
use crate::retries::{self, RetryKind};

const GUIDANCE: &str = "Keep the public signature and round the total.";
const OTHER: &str = "Drop the rounding instead.";

fn body(guidance: &str) -> Start {
    Start::parse(json!({ "guidance": guidance }).to_string().as_bytes()).unwrap()
}

/// `task:start` with `guidance`, run to the end of its Operation.
async fn start_guided(fake: &Arc<Fake>, task: i64, guidance: &str) {
    lifecycle::start(fake.host(), task, body(guidance))
        .await
        .unwrap();
    let operation = fake.operation_inputs().last().unwrap().0;
    let done = fake.settle(operation).await.unwrap();
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
}

/// Prepares a start with `guidance`, without sending its turn.
async fn prepare_guided(task: i64, guidance: &str) -> HostResult<bool> {
    tasks::transaction(Box::pin(prepare_start_with(task, Some(guidance)))).await
}

fn count(prompt: &str, text: &str) -> usize {
    prompt.matches(text).count()
}

/// The active agent's pending prompt, whatever its role.
async fn pending_prompt(task: i64) -> String {
    match store::workflow(task).await.unwrap().unwrap().step {
        Step::Agent(ActiveAgent {
            turn:
                Turn::Pending {
                    prompt: Some(prompt),
                    ..
                },
            ..
        }) => prompt,
        step => panic!("expected a queued turn, found {step:?}"),
    }
}

async fn guidance_of(task: i64) -> Vec<String> {
    store::workflow(task)
        .await
        .unwrap()
        .unwrap()
        .review
        .guidance
}

async fn flag(task: i64, reason: AttentionReason) {
    tasks_store::flag(task, reason, Some("Needs a start."), Utc::now())
        .await
        .unwrap();
}

/// A task at `review_limit`, with its implementer turn held.
async fn at_review_limit() -> Row {
    let group = task_with_instance().await;
    let first = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &first).await.unwrap();
    for n in 1..=2 {
        let verdict = changes_on(&sha(n), &format!("Finding {n}."));
        round(group.id, &n.to_string(), &sha(n), &verdict).await;
    }
    assert!(implementer_prompt(group.id).await.contains("Finding 2."));
    group
}

/// Makes the active turn an accepted one that ended, and flags `reason`.
async fn end_turn(task: i64, run: &str, role: Role, reason: AttentionReason) {
    super::tests::accept(task, run, role, "").await;
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    if let Step::Agent(ActiveAgent {
        turn: Turn::Accepted { terminal, .. },
        ..
    }) = &mut workflow.step
    {
        *terminal = true;
    }
    store::save(task, &workflow).await.unwrap();
    flag(task, reason).await;
}

/// Settles the pending check as a failure of the Project command.
async fn fail_check(task: i64) {
    let pending = pending_check(task).await.unwrap().unwrap();
    let failed = Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 1,
        output: "totals differ".into(),
        report: None,
        preview: None,
        capture: None,
    });
    let run = task_checks::Run {
        kind: task_checks::Kind::Command,
        refusal: None,
    };
    tasks::transaction(async {
        Box::pin(settle_check(
            task,
            pending.handoff_id,
            pending.commit,
            run,
            failed,
        ))
        .await
    })
    .await
    .unwrap()
    .expect("the check failed");
}

#[laravel::test(app = app)]
async fn guidance_steers_the_held_round_its_check_retry_and_its_review_only(_app: Application) {
    let group = at_review_limit().await;
    let held = implementer_prompt(group.id).await;

    assert!(prepare_guided(group.id, GUIDANCE).await.unwrap());
    let released = implementer_prompt(group.id).await;
    assert!(released.starts_with(&held), "{released}");
    assert_eq!(count(&released, GUIDANCE), 1, "{released}");
    tasks_store::clear(group.id, Utc::now()).await.unwrap();

    // The round's own check retry builds a fresh turn, which still carries it.
    deliver(group.id, "deliver-4", &sha(4)).await;
    fail_check(group.id).await;
    let repair = implementer_prompt(group.id).await;
    assert!(repair.contains("totals differ"), "{repair}");
    assert_eq!(count(&repair, GUIDANCE), 1, "{repair}");

    deliver(group.id, "deliver-5", &sha(5)).await;
    assert!(run_check(group.id).await.is_none());
    let reviewer = pending_prompt(group.id).await;
    assert!(reviewer.contains("Independently review"), "{reviewer}");
    assert!(
        reviewer.contains("Do not reject work because it follows the guidance."),
        "{reviewer}"
    );
    assert_eq!(count(&reviewer, GUIDANCE), 1, "{reviewer}");

    // The verdict ends the round: the next one, released by a bare start, knows nothing of it.
    review(
        group.id,
        "review-5",
        &changes_on(&sha(5), "Still a finding."),
    )
    .await;
    assert_eq!(guidance_of(group.id).await, Vec::<String>::new());
    assert!(super::review_guard_tests::start(group.id).await);
    let next = implementer_prompt(group.id).await;
    assert!(next.contains("Still a finding."), "{next}");
    assert_eq!(count(&next, GUIDANCE), 0, "{next}");
    tasks_store::clear(group.id, Utc::now()).await.unwrap();
    deliver(group.id, "deliver-6", &sha(6)).await;
    assert!(run_check(group.id).await.is_none());
    assert_eq!(count(&pending_prompt(group.id).await, GUIDANCE), 0);
    let approval = super::review_guard_tests::approve_open(group.id, &sha(6)).await;
    review(group.id, "review-6", &approval).await;
    assert!(matches!(
        store::workflow(group.id).await.unwrap().unwrap().step,
        Step::Approved(_)
    ));
}

#[laravel::test(app = app)]
async fn guidance_joins_the_new_turn_of_a_failed_check_and_of_an_ended_turn(_app: Application) {
    let group = task_with_instance().await;
    let first = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &first).await.unwrap();
    // The same failing commit twice stops at `check_failed`.
    for run in ["deliver-1", "deliver-2"] {
        deliver(group.id, run, &sha(1)).await;
        fail_check(group.id).await;
    }
    assert!(prepare_guided(group.id, GUIDANCE).await.unwrap());
    let repair = implementer_prompt(group.id).await;
    assert!(repair.contains(RESUME_REPAIR_INSTRUCTION), "{repair}");
    assert_eq!(count(&repair, GUIDANCE), 1, "{repair}");

    // More guidance in the same round follows the earlier one; the same text is never doubled.
    for (run, reason, guidance, texts) in [
        (
            "deliver-3",
            AttentionReason::TurnFailed,
            OTHER,
            [GUIDANCE, OTHER],
        ),
        (
            "deliver-4",
            AttentionReason::MissingReceipt,
            GUIDANCE,
            [OTHER, GUIDANCE],
        ),
    ] {
        end_turn(group.id, run, Role::Implementer, reason).await;
        assert!(prepare_guided(group.id, guidance).await.unwrap());
        let retried = implementer_prompt(group.id).await;
        assert!(retried.contains("Retry the previous"), "{retried}");
        assert_eq!(count(&retried, GUIDANCE), 1, "{retried}");
        assert_eq!(count(&retried, OTHER), 1, "{retried}");
        assert_eq!(guidance_of(group.id).await, texts);
    }

    // The automatic stalled-turn retry rebuilds the prompt without a caller and keeps it.
    end_turn(
        group.id,
        "deliver-5",
        Role::Implementer,
        AttentionReason::TurnFailed,
    )
    .await;
    let fake = fake("awake").await;
    retry_stalled_turn(&fake.host(), group.id).await.unwrap();
    let sent = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert_eq!(count(&sent, GUIDANCE), 1, "{sent}");
    assert_eq!(count(&sent, OTHER), 1, "{sent}");

    // A running task that lost its first turn gets it with the guidance.
    tasks_store::sql("DELETE FROM task_workflows WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    flag(group.id, AttentionReason::TurnFailed).await;
    assert!(prepare_guided(group.id, OTHER).await.unwrap());
    assert_eq!(count(&implementer_prompt(group.id).await, OTHER), 1);
}

/// A conflict with the base can take over a round whose review has no verdict yet: the refreshed round keeps the guidance.
#[laravel::test(app = app)]
async fn guidance_survives_a_conflict_round_that_replaces_the_review(_app: Application) {
    let group = at_review_limit().await;
    assert!(prepare_guided(group.id, GUIDANCE).await.unwrap());
    tasks_store::clear(group.id, Utc::now()).await.unwrap();
    let implementer = store::agent_for(group.id, Role::Implementer).await.unwrap();
    deliver(group.id, "deliver-4", &sha(4)).await;
    assert!(run_check(group.id).await.is_none());

    let merge = MergeRound {
        head: sha(4),
        base: sha(9),
        base_branch: "main".into(),
    };
    let request = Uuid::now_v7();
    tasks::transaction(async {
        begin_merge_round(group.id, implementer, merge, request, "Merge the base.").await
    })
    .await
    .unwrap();
    let prompt = implementer_prompt(group.id).await;
    assert!(prompt.contains("Merge the base."), "{prompt}");
    assert_eq!(count(&prompt, GUIDANCE), 1, "{prompt}");
    assert_eq!(guidance_of(group.id).await, [GUIDANCE]);
}

/// Everything a refused start must leave as it was.
async fn state(fake: &Fake, task: i64) -> Value {
    let row = tasks::find(task).await.unwrap();
    let binding = tasks_store::start_record(task).await.unwrap();
    let retry = retries::get(task, RetryKind::Wake).await.unwrap();
    json!({
        "status": row.status,
        "attention": row.attention.map(|a| (a.reason.as_str().to_owned(), a.message)),
        "workflow": store::workflow(task).await.unwrap(),
        "start_policy": binding.and_then(|binding| binding.start_policy),
        "applied_policy": tasks_store::applied_policy(task).await.unwrap(),
        "retry": retry.map(|retry| (retry.attempts, retry.last_error)),
        "wake": tasks_store::wake_requested(task).await.unwrap(),
        "operations": fake.operation_inputs().len(),
        "calls": fake.calls(),
    })
}

async fn refused(fake: &Arc<Fake>, task: i64, guidance: &str) {
    retries::record(task, RetryKind::Wake, "Synthetic failure.", None)
        .await
        .unwrap();
    let before = state(fake, task).await;
    let error = lifecycle::start(fake.host(), task, body(guidance))
        .await
        .unwrap_err();
    assert_eq!(
        (error.status, error.code),
        (409, "tasks.guidance_unused"),
        "{before}"
    );
    assert!(!error.message.contains(guidance));
    assert_eq!(state(fake, task).await, before);
}

#[laravel::test(app = app)]
async fn guidance_repeated_while_the_instance_wakes_is_added_once(_app: Application) {
    let group = at_review_limit().await;
    let guard = r#"{"allowed_models":["claude-opus-5-5"],"max_requests":7}"#;
    tasks_store::set_applied_policy(group.id, Some(guard))
        .await
        .unwrap();
    let fake = fake("asleep").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));

    start_guided(&fake, group.id, GUIDANCE).await;
    let saved = implementer_prompt(group.id).await;
    assert_eq!(count(&saved, GUIDANCE), 1, "{saved}");
    start_guided(&fake, group.id, &format!("  {GUIDANCE}\n")).await;
    assert_eq!(implementer_prompt(group.id).await, saved);
    refused(&fake, group.id, OTHER).await;
    assert!(fake.prompts.lock().unwrap().is_empty());

    gate.notify_one();
    woken(&fake).await;
    let sent = fake.prompts.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("Finding 2."), "{}", sent[0]);
    assert_eq!(count(&sent[0], GUIDANCE), 1, "{}", sent[0]);
    // Guidance alone rewrites neither the guard nor its request limit.
    assert_eq!(
        tasks_store::applied_policy(group.id)
            .await
            .unwrap()
            .as_deref(),
        Some(guard)
    );
}

#[laravel::test(app = app)]
async fn guidance_no_unsent_implementer_turn_can_use_is_refused_without_a_trace(_app: Application) {
    let group = at_review_limit().await;
    let task = group.id;
    let fake = fake("asleep").await;

    // A turn a bare start already released waits without guidance.
    assert!(super::review_guard_tests::start(task).await);
    refused(&fake, task, GUIDANCE).await;

    // A dispatch Conn never acknowledged goes out again under its request ID, also when it carries this guidance.
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    workflow.review.guide(GUIDANCE);
    workflow.guide_pending();
    store::save(task, &workflow).await.unwrap();
    *fake.power.lock().unwrap() = "awake";
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.timeout", "Lost reply."));
    // The lost reply is flagged on the task, not returned.
    dispatch_with_host(&fake.host(), task).await.unwrap();
    assert_eq!(fake.calls(), ["task_turn"]);
    *fake.turn_refusal.lock().unwrap() = None;
    refused(&fake, task, GUIDANCE).await;
    refused(&fake, task, OTHER).await;

    // A check that could not run is only run again.
    deliver(task, "deliver-4", &sha(4)).await;
    flag(task, AttentionReason::CheckFailed).await;
    refused(&fake, task, GUIDANCE).await;

    // A failed reviewer turn resumes the review.
    tasks_store::clear(task, Utc::now()).await.unwrap();
    assert!(run_check(task).await.is_none());
    end_turn(
        task,
        "review-4",
        Role::Reviewer,
        AttentionReason::TurnFailed,
    )
    .await;
    refused(&fake, task, GUIDANCE).await;

    // A publication retry sends no turn.
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    workflow.step = Step::Approved(sha(4));
    store::save(task, &workflow).await.unwrap();
    store::progress(task, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    flag(task, AttentionReason::PublishFailed).await;
    refused(&fake, task, GUIDANCE).await;
}

#[laravel::test(app = app)]
async fn guidance_on_a_todo_task_keeps_its_retry_and_kept_start_policy(_app: Application) {
    let task = super::durable_start_tests::task("todo", NAME).await;
    tasks_store::restore_start_policy(task, r#"{"max_requests":7}"#)
        .await
        .unwrap();
    tasks_store::sql("UPDATE task_instances SET start_requested_at = NULL WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    let fake = fake("awake").await;
    refused(&fake, task, GUIDANCE).await;
    assert_eq!(
        state(&fake, task).await["start_policy"],
        r#"{"max_requests":7}"#
    );
    assert_eq!(fake.clone_calls(), 0);
    assert_ne!(
        tasks_store::start_record(task)
            .await
            .unwrap()
            .unwrap()
            .instance_id,
        Some(INSTANCE)
    );
}
