//! The gates of a manual task: where it pauses, what `task:step` sends or replaces, edits at a gate, and parking. The
//! steps run against the wake tests' fake Host.

use super::*;
use crate::{
    interventions, park,
    workflow::{
        gate::{self, StepInput},
        review_guard_tests::{
            approval_of, approve_resolved, changes_on, deliver, delivery_of, run_check,
            run_check_as, sha,
        },
        tests::observe_receipt,
    },
};

const READY: &str = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";

async fn set(sql: &'static str, task: i64) {
    tasks_store::sql(sql)
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
}

/// A manual task on its awake Linux copy of a Project that serves no web, with its first turn queued.
pub(super) async fn manual() -> i64 {
    let id = task_with_instance().await.id;
    set(
        "UPDATE tasks SET mode = 'interactive', owner_environment_id = 'env', owner_thread_id = 'thread-gate' WHERE id = ?1",
        id,
    )
    .await;
    assert!(prepare_start(id).await.unwrap());
    id
}

fn input(body: &Value) -> StepInput {
    StepInput::parse(body.to_string().as_bytes()).unwrap()
}

async fn step(fake: &Arc<Fake>, task: i64, body: Value) -> HostResult<Value> {
    let _lock = fake.host().lock(SLUG, &task.to_string()).await?;
    let outcome = gate::step(&fake.host(), task, input(&body)).await?;
    Ok(json!(outcome))
}

async fn refused(fake: &Arc<Fake>, task: i64, body: Value) -> (u16, &'static str) {
    let before = json!(store::workflow(task).await.unwrap());
    let refusal = step(fake, task, body).await.unwrap_err();
    assert_eq!(json!(store::workflow(task).await.unwrap()), before);
    (refusal.status, refusal.code)
}

async fn publish_before_review(fake: &Arc<Fake>, task: i64, expected: &str) {
    let before = json!(store::workflow(task).await.unwrap());
    let refusal = step(
        fake,
        task,
        json!({"action": "publish", "override_reason": "Ready."}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        (refusal.status, refusal.code),
        (409, "tasks.step_not_allowed")
    );
    assert_eq!(refusal.message, expected);
    assert_eq!(json!(store::workflow(task).await.unwrap()), before);
}

/// The turn the fake Conn accepted ends with `receipt`.
async fn answer(task: i64, receipt: &Value) {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected an agent turn")
    };
    let Turn::Accepted { run_id, .. } = &active.turn else {
        panic!("expected a sent turn")
    };
    let thread = store::agent(active.id)
        .await
        .unwrap()
        .conversation_id
        .unwrap();
    // The receipt is named after the turn's own handoff.
    let handoff = active.handoffs.last().unwrap().clone();
    let turn = (active.id, thread);
    let mut named = store::workflow(task).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut named.step {
        remember(&mut active.handoffs, run_id);
    }
    store::save(task, &named).await.unwrap();
    assert_ne!(&handoff, run_id);
    observe_receipt(task, &turn, run_id, receipt).await;
}

async fn gate_of(task: i64) -> Value {
    tasks::show(task).await.unwrap()["manual_gate"].clone()
}

async fn kinds(task: i64) -> Vec<(String, Option<String>)> {
    interventions::view(task)
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["kind"].as_str().unwrap().to_owned(),
                row["reason"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

/// The task delivers `n`, its check passes, Hub publishes the managed draft pull request and starts the independent
/// reviewer without pausing, and the reviewer answers with `verdict`.
async fn draft_reviewed(fake: &Arc<Fake>, task: i64, n: u8, verdict: &Value) {
    let head = sha(n);
    deliver(task, &format!("deliver-{n}"), &head).await;
    assert!(run_check(task).await.is_none());
    assert_eq!(gate_of(task).await, Value::Null);
    publish::schedule(fake.host(), task);
    published_now(fake, task, &head).await;
    answer(task, verdict).await;
}

/// [`draft_reviewed`] with a change request settled through [`return_findings`], pausing at `review_finished`.
async fn draft_rejected(fake: &Arc<Fake>, task: i64, n: u8, verdict: &Value) {
    draft_reviewed(fake, task, n, verdict).await;
    assert!(
        !tasks::transaction(return_findings(task, &sha(n), None))
            .await
            .unwrap()
    );
}

/// The task delivers `n` without a configured Project check, pauses at `implement_finished`, steps into review, and
/// gets `verdict`.
async fn unconfigured_reviewed(fake: &Arc<Fake>, task: i64, n: u8, verdict: &Value) {
    deliver(task, &format!("deliver-{n}"), &sha(n)).await;
    assert!(
        run_check_as(task, task_checks::Kind::Verification)
            .await
            .is_none()
    );
    assert_eq!(gate_of(task).await, "implement_finished");
    step(fake, task, json!({"action": "review"})).await.unwrap();
    answer(task, verdict).await;
}

async fn published_now(fake: &Fake, task: i64, head: &Commit) {
    for _ in 0..400 {
        if publish::already_published(task, head).await.unwrap()
            && !should_publish(task).await.unwrap()
            && fake.task_locks.load(std::sync::atomic::Ordering::SeqCst) == 0
        {
            park::settled().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("not published: {:?}", fake.calls());
}

fn count(fake: &Fake, call: &str) -> usize {
    fake.calls().iter().filter(|seen| **seen == call).count()
}

/// The clean path of an exception-gated manual Linux task: a passing check opens the managed draft PR and dispatches
/// the independent reviewer in parallel with hosted CI without pausing at `implement_finished`, and an approval
/// advances to Ready when CI turns green without pausing at `review_finished` or waking the owner for routine gates.
#[laravel::test(app = app)]
async fn a_clean_manual_task_opens_a_draft_pr_and_advances_without_gate_pauses(_app: Application) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    let host = fake.host();
    crate::deliveries::settled().await;
    fake.deliveries.lock().unwrap().clear();

    let first = store::workflow(task).await.unwrap().unwrap();
    assert!(first.gate.is_none() && first.interactive.is_none());
    // The first turn is the one autopilot sends, and it needs no step.
    dispatch_with_host(&host, task).await.unwrap();
    assert!(fake.prompts.lock().unwrap()[0].starts_with("Implement the requested work."));
    answer(task, &delivery_of(&sha(1))).await;
    assert_eq!(gate_of(task).await, Value::Null, "the check still runs");

    // Passing check opens the managed draft PR and dispatches the independent reviewer automatically.
    check_passes(task).await;
    assert_eq!(gate_of(task).await, Value::Null);
    assert!(should_publish(task).await.unwrap());
    publish::schedule(Arc::clone(&host), task);
    published_now(&fake, task, &sha(1)).await;
    assert_eq!(count(&fake, "export_task_branch"), 1);
    assert_eq!(count(&fake, "ready_task_pull_request"), 1);
    assert_eq!(count(&fake, "task_turn"), 2);
    assert_eq!(tasks::find(task).await.unwrap().status, "reviewing");
    assert!(
        draft(task)
            .await
            .unwrap()
            .is_some_and(|d| d.head == sha(1) && !d.ready && !d.reviewed && !d.update_body)
    );
    assert_eq!(
        refused(&fake, task, json!({"action": "review"})).await,
        (409, "tasks.not_at_gate")
    );

    // Reviewer approves while hosted CI is still pending: no review_finished gate, and the task parks awaiting CI.
    answer(task, &approval_of(&sha(1))).await;
    assert_eq!(gate_of(task).await, Value::Null);
    assert!(approved_draft_awaits_ci(task).await.unwrap());
    assert!(park::consider(&host, task).await.unwrap());
    super::park_tests::parked(&fake).await;
    assert_eq!(fake.power(), "asleep");

    // Hosted CI turns green: join approves without pausing and Ready promotion completes the draft lifecycle.
    observe_ci(task, &sha(1), CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(tasks::transaction(join(task, &sha(1), None)).await.unwrap());
    assert_eq!(gate_of(task).await, Value::Null);
    assert_eq!(
        tasks::find(task).await.unwrap().status,
        "waiting_for_review"
    );
    ready(task, &sha(1)).await.unwrap();
    assert!(
        draft(task)
            .await
            .unwrap()
            .is_some_and(|d| d.head == sha(1) && d.ready)
    );
    assert_eq!(kinds(task).await, []);

    // The clean path pauses nowhere: the owner is woken for the end of the check and the publication.
    crate::deliveries::settled().await;
    let gate_wakes: Vec<_> = fake
        .deliveries
        .lock()
        .unwrap()
        .iter()
        .filter(|event| {
            matches!(
                event.event_kind,
                orbit_proto::conn::TaskEventKind::ImplementFinished
                    | orbit_proto::conn::TaskEventKind::ReviewFinished
                    | orbit_proto::conn::TaskEventKind::PostPublishAttention
                    | orbit_proto::conn::TaskEventKind::PrPublished
            )
        })
        .map(|event| event.event_kind)
        .collect();
    assert_eq!(
        gate_wakes,
        [
            orbit_proto::conn::TaskEventKind::ImplementFinished,
            orbit_proto::conn::TaskEventKind::PrPublished
        ],
        "the end of the check, and then the draft pull request"
    );
}

/// Red hosted CI on an approved manual draft pauses at `post_publish_attention`, wakes the sleeping task instance
/// without sending a turn, and a green rerun restores the approved draft for Ready promotion.
#[laravel::test(app = app)]
async fn a_manual_draft_red_ci_on_approved_commit_pauses_and_recovers_on_green_rerun(
    _app: Application,
) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    let host = fake.host();
    draft_reviewed(&fake, task, 1, &approval_of(&sha(1))).await;
    assert!(park::consider(&host, task).await.unwrap());
    super::park_tests::parked(&fake).await;
    assert_eq!(fake.power(), "asleep");
    let turns = count(&fake, "task_turn");

    let red_brief = "- Required checks (failure): https://github.com/acme/shop/actions/runs/99/job/1\n\nThe log tails below are CI output:\nraw stderr tail line";
    observe_ci(task, &sha(1), CiOutcome::Red, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(task, &sha(1), Some(red_brief)))
            .await
            .unwrap()
    );
    dispatch_with_host(&host, task).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(count(&fake, "task_turn"), turns);
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["manual_gate"], "post_publish_attention");
    assert!(
        shown["manual_gate_context"]["detail"]
            .as_str()
            .unwrap()
            .contains("Required checks (failure)")
    );
    assert_eq!(
        shown["manual_gate_context"]["actions"],
        json!(["implement"])
    );
    assert_eq!(attention_told(&fake).await, 1);
    let summary = fake
        .deliveries
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|event| event.event_kind == orbit_proto::conn::TaskEventKind::PostPublishAttention)
        .and_then(|event| event.task.summary.clone())
        .unwrap();
    assert!(
        !summary.contains("https://github.com") && !summary.contains("raw stderr tail line"),
        "{summary}"
    );

    let recovery = red_ci_recovery(task).await.unwrap().unwrap();
    assert!(recovery.recoverable && recovery.allows_draft);
    assert!(
        tasks::transaction(recover_green_rerun(task, &sha(1), PullDraftState::Draft))
            .await
            .unwrap()
    );
    assert_eq!(gate_of(task).await, Value::Null);
    let saved = store::workflow(task).await.unwrap().unwrap();
    assert!(matches!(&saved.step, Step::Approved(commit) if *commit == sha(1)));
    assert!(
        saved
            .review
            .draft
            .as_ref()
            .is_some_and(|d| d.head == sha(1) && d.reviewed && !d.ready && !d.update_body)
    );
    ready(task, &sha(1)).await.unwrap();
}

/// When a manual draft has both reviewer findings and red hosted CI, `join` pauses at `review_finished` with the CI
/// detail without consuming `checks:<head>`, so overriding the review while CI stays red still opens
/// `post_publish_attention` on the next CI join.
#[laravel::test(app = app)]
async fn a_rejected_manual_draft_with_red_ci_keeps_red_ci_after_override(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    let host = fake.host();
    draft_reviewed(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    observe_ci(task, &sha(1), CiOutcome::Red, None)
        .await
        .unwrap();
    assert!(
        !tasks::transaction(join(task, &sha(1), Some("job `test` failed")))
            .await
            .unwrap()
    );
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["manual_gate"], "review_finished");
    assert!(
        shown["manual_gate_context"]["detail"]
            .as_str()
            .unwrap()
            .contains("job `test` failed")
    );
    assert!(
        feedback::completed(task, &FeedbackSource::Checks(sha(1)))
            .await
            .unwrap()
            .is_none()
    );

    step(
        &fake,
        task,
        json!({"action": "publish", "override_reason": "Ship the fix."}),
    )
    .await
    .unwrap();
    published_now(&fake, task, &sha(1)).await;
    assert_eq!(count(&fake, "export_task_branch"), 1);
    assert!(
        fake.pull_text
            .lock()
            .unwrap()
            .contains("published this commit over the findings")
    );

    observe_ci(task, &sha(1), CiOutcome::Red, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(task, &sha(1), Some("job `test` failed")))
            .await
            .unwrap()
    );
    dispatch_with_host(&host, task).await.unwrap();
    assert_eq!(gate_of(task).await, "post_publish_attention");
}

/// Concurrent feedback arriving while a manual review override still needs to patch the managed draft PR body must
/// wait for the body patch rather than dropping `draft.update_body`.
#[laravel::test(app = app)]
async fn feedback_during_draft_override_body_update_waits_for_the_body_patch(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;

    // Record the override and leave `draft.update_body = true` pending before publication runs.
    let group = tasks::find(task).await.unwrap();
    let objectives = carry::digest(group.objectives.as_deref().unwrap_or_default()).unwrap();
    let handoff = raw_state(task).await["gate"]["review"]["handoff"].as_i64();
    interventions::record(
        task,
        interventions::Kind::ReviewOverride,
        interventions::Subject {
            gate: Some(crate::model::GateKind::ReviewFinished),
            reason: Some("Ship the fix."),
            commit: Some(&sha(1)),
            handoff,
            objectives: Some(&objectives),
        },
    )
    .await
    .unwrap();
    let mut wf = store::workflow(task).await.unwrap().unwrap();
    wf.gate = None;
    wf.step = Step::Approved(sha(1));
    wf.review.draft = Some(Draft {
        head: sha(1),
        needs_evidence: false,
        ci: None,
        reviewed: true,
        rejection: None,
        ready: false,
        update_body: true,
    });
    store::save(task, &wf).await.unwrap();
    store::progress(task, TaskStatus::WaitingForReview)
        .await
        .unwrap();

    // Feedback queues without dropping `draft.update_body` or opening the gate early.
    assert_eq!(
        record_feedback(task, feedback()).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    assert_eq!(gate_of(task).await, Value::Null);
    assert!(draft(task).await.unwrap().is_some_and(|d| d.update_body));
    assert!(should_publish(task).await.unwrap());

    // Once the draft body update completes, `next_feedback` opens `post_publish_attention`.
    publish::schedule(fake.host(), task);
    published_now(&fake, task, &sha(1)).await;
    assert!(
        fake.pull_text
            .lock()
            .unwrap()
            .contains("published this commit over the findings")
    );
    assert_eq!(gate_of(task).await, "post_publish_attention");
}

#[laravel::test(app = app)]
async fn a_failed_check_pauses_and_only_an_implement_step_repairs_it(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    deliver(task, "deliver-1", &sha(1)).await;
    // More failures than autopilot repairs: each one only pauses.
    for n in 1..=5 {
        let pending = pending_check(task).await.unwrap().unwrap();
        let failed = Ok(Checked {
            objective_results: vec![],
            project_exit_code: None,
            deliverables: Vec::new(),
            exit_code: 7,
            output: "boom".into(),
            report: None,
        });
        let run = task_checks::Run {
            kind: task_checks::Kind::Command,
            project: true,
            refusal: None,
        };
        let refusal = Box::pin(tasks::transaction(async {
            Box::pin(settle_and_record(
                task,
                pending.handoff_id,
                pending.commit,
                run,
                failed,
            ))
            .await
        }))
        .await
        .unwrap()
        .0
        .unwrap();
        assert_eq!(refusal.code, "tasks.check_failed");
        let shown = tasks::show(task).await.unwrap();
        assert_eq!(shown["manual_gate"], "implement_finished", "failure {n}");
        assert_eq!(shown["needs_attention"], false);
        assert_eq!(shown["manual_gate_context"]["check"]["exit_code"], 7);
        publish_before_review(
            &fake,
            task,
            "Every new candidate commit requires an independent review before publishing. Pass the check and use action review first.",
        ).await;
        assert_eq!(
            shown["manual_gate_context"]["actions"],
            json!(["implement"])
        );
        assert_eq!(
            refused(
                &fake,
                task,
                json!({"action": "review", "override_reason": "It is fine."})
            )
            .await,
            (409, "tasks.check_not_passed")
        );
        step(&fake, task, json!({"action": "implement"}))
            .await
            .unwrap();
        assert!(
            fake.prompts
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .contains("exited with code 7")
        );
        answer(task, &delivery_of(&sha(n + 1))).await;
    }
}

#[laravel::test(app = app)]
async fn a_rejection_goes_back_with_guidance_and_no_review_limit_stops_the_caller(
    _app: Application,
) {
    let task = manual().await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "The total is wrong.")).await;
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["manual_gate"], "review_finished");
    let review = &shown["manual_gate_context"]["review"];
    assert_eq!(review["verdict"], "changes_requested");
    assert_eq!(review["findings"][0]["description"], "The total is wrong.");
    let turns = count(&fake, "task_turn");

    // One more rejected round than a delivery loop has reviews.
    for n in 2..=5u8 {
        step(
            &fake,
            task,
            json!({"action": "implement", "guidance": format!("Round it in step {n}.")}),
        )
        .await
        .unwrap();
        let prompt = fake.prompts.lock().unwrap().last().unwrap().clone();
        assert!(prompt.contains("The total is wrong."), "{prompt}");
        assert!(
            prompt.contains(&format!("Round it in step {n}.")),
            "{prompt}"
        );
        answer(task, &delivery_of(&sha(n))).await;
        assert!(run_check(task).await.is_none());
        assert_eq!(gate_of(task).await, Value::Null);
        publish::schedule(fake.host(), task);
        published_now(&fake, task, &sha(n)).await;
        let verdict =
            super::super::review_guard_tests::blocked(&sha(n), &[("F1", "still_blocking")], &[]);
        answer(task, &verdict).await;
        assert!(
            !tasks::transaction(return_findings(task, &sha(n), None))
                .await
                .unwrap()
        );
        assert_eq!(gate_of(task).await, "review_finished", "round {n}");
        assert!(tasks::find(task).await.unwrap().attention.is_none());
    }
    assert_eq!(count(&fake, "task_turn"), turns + 8);
    assert_eq!(
        kinds(task).await[0],
        ("guidance".into(), Some("Round it in step 2.".into()))
    );
}

#[laravel::test(app = app)]
async fn an_override_publishes_a_rejected_commit_with_its_reason_recorded(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    assert_eq!(
        refused(&fake, task, json!({"action": "publish"})).await,
        (422, "tasks.override_required")
    );
    assert!(
        crate::merge::approval(task, &sha(1))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        StepInput::parse(br#"{"action":"publish","override_reason":"  "}"#)
            .unwrap_err()
            .code,
        "validation_failed"
    );

    set("UPDATE tasks SET number = 927 WHERE id = ?1", task).await;
    let reason = "The name follows the module.";
    let outcome = step(
        &fake,
        task,
        json!({"action": "publish", "override_reason": reason}),
    )
    .await
    .unwrap();
    assert_eq!(outcome["overrides_review"], true);
    published_now(&fake, task, &sha(1)).await;
    // The override updated the managed draft PR body in place without re-exporting or re-pushing.
    assert_eq!(count(&fake, "export_task_branch"), 1);
    assert!(
        draft(task)
            .await
            .unwrap()
            .is_some_and(|d| d.head == sha(1) && d.reviewed && !d.ready && !d.update_body)
    );
    let shown = tasks::find(task).await.unwrap();
    assert_eq!(shown.status, "waiting_for_review");
    // The merge queue takes the override as the approval of this commit, and of no other.
    assert!(repair_allows_merge(task, &sha(1)).await.unwrap());
    assert!(
        crate::merge::approval(task, &sha(1))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        crate::merge::approval(task, &sha(2))
            .await
            .unwrap()
            .is_none()
    );
    let body = fake.pull_text.lock().unwrap().clone();
    assert!(body.starts_with("Orbit task PPP-927."), "{body}");
    assert!(!body.contains(reason));
    assert_eq!(
        kinds(task).await,
        [("review_override".into(), Some(reason.into()))]
    );
    // When hosted CI turns green on the overridden draft, join preserves the approval rather than re-rejecting.
    observe_ci(task, &sha(1), CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(!tasks::transaction(join(task, &sha(1), None)).await.unwrap());
    assert_eq!(gate_of(task).await, Value::Null);
    ready(task, &sha(1)).await.unwrap();
    assert!(
        draft(task)
            .await
            .unwrap()
            .is_some_and(|d| d.head == sha(1) && d.ready)
    );
}

#[laravel::test(app = app)]
async fn overriding_a_ci_repair_replaces_the_published_body(_app: Application) {
    let task = manual().await;
    published(&tasks::find(task).await.unwrap()).await;
    let fake = fake("awake").await;
    record_feedback(task, red_ci(&commit(HEAD))).await.unwrap();
    step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap();
    answer(task, &delivery_of(&sha(2))).await;
    assert!(run_check(task).await.is_none());
    publish::schedule(fake.host(), task);
    published_now(&fake, task, &sha(2)).await;
    answer(task, &changes_on(&sha(2), "Rename the helper.")).await;
    assert!(
        !tasks::transaction(return_findings(task, &sha(2), None))
            .await
            .unwrap()
    );
    assert!(
        store::workflow(task)
            .await
            .unwrap()
            .unwrap()
            .preserve_pr_body
    );
    step(
        &fake,
        task,
        json!({"action": "publish", "override_reason": "The name is correct."}),
    )
    .await
    .unwrap();
    published_now(&fake, task, &sha(2)).await;
    assert!(
        fake.pull_text
            .lock()
            .unwrap()
            .contains("published this commit over the findings")
    );
    assert!(
        !store::workflow(task)
            .await
            .unwrap()
            .unwrap()
            .preserve_pr_body
    );
}

/// A missing Project command pauses at `implement_finished` with its warning. Stepping into review and receiving an
/// approval auto-advances to publication without pausing at `review_finished`, while a rejection pauses and preserves
/// the warning in the override text.
#[laravel::test(app = app)]
async fn an_unconfigured_check_opens_the_gates_with_its_warning(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    let host = fake.host();
    deliver(task, "deliver-1", &sha(1)).await;
    let kind = task_checks::Kind::Verification;
    assert!(run_check_as(task, kind).await.is_none());
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["manual_gate"], "implement_finished");
    let context = &shown["manual_gate_context"];
    let warning = "Warning — No Project check configured. Verified the clean checkout of the candidate commit; no command ran.";
    assert_eq!(
        context["check"],
        json!({"status": "unconfigured", "exit_code": null, "summary": warning})
    );
    assert_eq!(context["actions"], json!(["implement", "review"]));
    assert_eq!(context["next_turn"]["role"], "reviewer");
    assert!(context["next_turn"].get("prompt").is_none(), "{context}");
    assert!(
        gate::held_prompt(task)
            .await
            .unwrap()
            .unwrap()
            .contains("Independently review checked commit")
    );
    publish_before_review(
        &fake,
        task,
        "Every new candidate commit requires an independent review before publishing. Use action review first.",
    )
    .await;
    // A restart leaves the task at its gate, and task:start does not go around it.
    reconcile(&host).await.unwrap();
    assert_eq!(gate_of(task).await, "implement_finished");
    assert_eq!(
        gate::refuse_start(&tasks::find(task).await.unwrap())
            .await
            .unwrap_err()
            .code,
        "tasks.manual_gate"
    );

    step(&fake, task, json!({"action": "review"}))
        .await
        .unwrap();
    answer(task, &changes_on(&sha(1), "Rename the helper.")).await;
    assert_eq!(gate_of(task).await, "review_finished");
    step(
        &fake,
        task,
        json!({"action": "publish", "override_reason": "The name follows the module."}),
    )
    .await
    .unwrap();
    published_now(&fake, task, &sha(1)).await;
    let text = fake.pull_text.lock().unwrap().clone();
    assert_eq!(text.matches(warning).count(), 1, "{text}");
    assert!(!text.contains("Local checks passed"), "{text}");
}

/// When the reviewer approves after an unconfigured check, Hub advances to publication without a review gate.
#[laravel::test(app = app)]
async fn an_unconfigured_check_approval_advances_without_a_review_gate(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    unconfigured_reviewed(&fake, task, 1, &approval_of(&sha(1))).await;
    assert_eq!(gate_of(task).await, Value::Null);
    assert!(should_publish(task).await.unwrap());
}

async fn edit_refused(task: i64, body: &Value, status: u16, code: &str) {
    let refusal = tasks::update(task, body).await.unwrap_err();
    assert_eq!((refusal.status, refusal.code), (status, code), "{body}");
}

async fn objectives_locked(task: i64) {
    let both = objectives("New proof", "cargo test --test new");
    let only = json!({"objectives": both["objectives"]});
    for edit in [only, both] {
        edit_refused(task, &edit, 409, "tasks.step_in_flight").await;
    }
}

async fn change_brief(task: i64, problem: &str) -> Value {
    let brief = READY.replace("It is broken.", problem);
    let shown = tasks::update(task, &json!({"brief": brief})).await.unwrap();
    assert_eq!(shown["brief"], brief);
    shown
}

#[laravel::test(app = app)]
async fn a_manual_brief_edit_before_the_first_turn_records_a_version_without_a_gate(
    _app: Application,
) {
    let task = task_with_instance().await.id;
    set("UPDATE tasks SET mode = 'interactive' WHERE id = ?1", task).await;
    let _fake = fake("awake").await;
    objectives_locked(task).await;
    let shown = change_brief(task, "Before the first turn").await;
    assert!(store::workflow(task).await.unwrap().is_none());
    let history = interventions::view(task).await.unwrap();
    let edits = history.as_array().unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["kind"], "brief_edit");
    assert_eq!(edits[0]["gate"], Value::Null);
    let version = shown["brief_review"]["version"].as_i64().unwrap();
    let same = change_brief(task, "Before the first turn").await;
    assert_eq!(same["brief_review"]["version"], version);
    assert_eq!(interventions::view(task).await.unwrap(), history);
    let next = change_brief(task, "Another correction").await;
    assert_eq!(next["brief_review"]["version"], version + 1);
    assert_eq!(next["brief_review"]["state"], "pending");
}

#[laravel::test(app = app)]
async fn only_an_unsent_implementer_prompt_picks_up_the_new_brief(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    objectives_locked(task).await;
    change_brief(task, "Queued correction").await;
    dispatch_with_host(&fake.host(), task).await.unwrap();
    let sent = fake.prompts.lock().unwrap()[0].clone();
    assert!(sent.contains("Queued correction") && !sent.contains("Fix checkout"));
    let state = raw_state(task).await;
    objectives_locked(task).await;
    change_brief(task, "While running").await;
    assert_eq!(raw_state(task).await, state);
    assert_eq!(fake.prompts.lock().unwrap().len(), 1);

    edit_refused(
        task,
        &json!({"brief": "Incomplete"}),
        422,
        "tasks.brief_invalid",
    )
    .await;
    let edit = json!({"brief": READY});
    fake.busy.lock().unwrap().push(task.to_string());
    edit_refused(task, &edit, 409, "extension.busy").await;
    fake.busy.lock().unwrap().clear();
    set("UPDATE tasks SET mode = NULL WHERE id = ?1", task).await;
    edit_refused(task, &edit, 409, "tasks.not_in_backlog").await;
    assert!(
        tasks::find(task)
            .await
            .unwrap()
            .brief
            .contains("While running")
    );
}

#[laravel::test(app = app)]
async fn a_brief_edit_keeps_a_private_follow_up_prompt_absent(_app: Application) {
    let task = manual().await;
    let _fake = fake("awake").await;
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending { prompt, .. },
        ..
    }) = &mut workflow.step
    else {
        panic!("expected a pending turn");
    };
    *prompt = None;
    store::save(task, &workflow).await.unwrap();
    let before = raw_state(task).await;
    change_brief(task, "Private follow-up").await;
    assert_eq!(raw_state(task).await, before);
}

#[laravel::test(app = app)]
async fn a_brief_edit_during_wake_keeps_step_guidance(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    let host = fake.host();
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Fix the cart.")).await;
    // A failed check after a guided repair keeps prior guidance; stepping and editing the brief must not duplicate it.
    let prior = "Keep helper A untouched.";
    step(
        &fake,
        task,
        json!({"action": "implement", "guidance": prior}),
    )
    .await
    .unwrap();
    answer(task, &delivery_of(&sha(2))).await;
    let pending = pending_check(task).await.unwrap().unwrap();
    let failed = Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 7,
        output: "boom".into(),
        report: None,
    });
    let run = task_checks::Run {
        kind: task_checks::Kind::Command,
        project: true,
        refusal: None,
    };
    let refusal = Box::pin(tasks::transaction(async {
        Box::pin(settle_and_record(
            task,
            pending.handoff_id,
            pending.commit,
            run,
            failed,
        ))
        .await
    }))
    .await
    .unwrap()
    .0
    .unwrap();
    assert_eq!(refusal.code, "tasks.check_failed");
    park::asked(&host, task).await.unwrap();
    super::park_tests::parked(&fake).await;
    assert_eq!(fake.power(), "asleep");

    // Stepping into repair on a parked task adds caller guidance while the task instance wakes.
    let guidance = "Use the cached total instead of recomputing.";
    step(
        &fake,
        task,
        json!({"action": "implement", "guidance": guidance}),
    )
    .await
    .unwrap();
    assert_eq!(gate_of(task).await, Value::Null);
    change_brief(task, "Brief updated during wake").await;

    woken(&fake).await;
    dispatch_with_host(&host, task).await.unwrap();
    let sent = fake.prompts.lock().unwrap().last().unwrap().clone();
    assert!(
        sent.contains("Brief updated during wake") && !sent.contains("Fix checkout"),
        "{sent}"
    );
    assert_eq!(sent.matches(prior).count(), 1, "{sent}");
    assert_eq!(sent.matches(guidance).count(), 1, "{sent}");
}

#[laravel::test(app = app)]
async fn a_brief_edit_preserves_handoff_corrections_retries_and_unchanged_prompts(
    _app: Application,
) {
    let task = manual().await;
    let fake = fake("awake").await;
    let host = fake.host();
    dispatch_with_host(&host, task).await.unwrap();

    // A retry continuation queued by prepare_start keeps its retry instruction when the brief changes.
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Accepted { terminal, .. },
        ..
    }) = &mut workflow.step
    else {
        panic!("expected a sent turn");
    };
    *terminal = true;
    store::save(task, &workflow).await.unwrap();
    crate::flag_attention(
        task,
        AttentionReason::UnsavedWork,
        Some("Uncommitted work."),
    )
    .await
    .unwrap();
    assert!(prepare_start(task).await.unwrap());
    change_brief(task, "Updated before retry dispatch").await;
    let after_retry = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            prompt: Some(retried),
            ..
        },
        ..
    }) = after_retry.step
    else {
        panic!("expected a pending retry prompt");
    };
    assert!(
        retried.contains("Retry the previous turn, whose work Orbit could not take over"),
        "{retried}"
    );
    assert!(
        retried.contains("Updated before retry dispatch"),
        "{retried}"
    );

    // Submitting unchanged brief content skips prompt rebuilding and records no new intervention.
    let before_noop = raw_state(task).await;
    let before_history = interventions::view(task).await.unwrap();
    change_brief(task, "Updated before retry dispatch").await;
    assert_eq!(raw_state(task).await, before_noop);
    assert_eq!(interventions::view(task).await.unwrap(), before_history);

    // Automatic failed-turn continuation keeps CONTINUE_PROMPT even if an earlier instruction lingered.
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    if let Step::Agent(active) = &mut workflow.step {
        active.correcting = false;
        active.queue_prompt(super::failed_turn::CONTINUE_PROMPT.to_owned());
    }
    workflow.instruction = Some("Implement the requested work.".to_owned());
    store::save(task, &workflow).await.unwrap();
    change_brief(
        task,
        "Updated while failed-turn continuation awaits dispatch",
    )
    .await;
    let after_continue = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            prompt: Some(kept), ..
        },
        ..
    }) = after_continue.step
    else {
        panic!("expected a pending failed-turn continuation prompt");
    };
    assert_eq!(kept, super::failed_turn::CONTINUE_PROMPT);

    // A pending handoff correction keeps its handoff-only prompt even if an earlier instruction lingered.
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let correction_prompt = "Your turn ended with work that is not committed. Commit only known paths and write the delivery receipt.";
    if let Step::Agent(active) = &mut workflow.step {
        active.correcting = true;
        active.queue_prompt(correction_prompt.to_owned());
    }
    workflow.instruction = Some("Implement the requested work.".to_owned());
    store::save(task, &workflow).await.unwrap();
    change_brief(task, "Updated while correcting handoff").await;
    let after_correction = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            prompt: Some(kept), ..
        },
        ..
    }) = after_correction.step
    else {
        panic!("expected a pending correction prompt");
    };
    assert_eq!(kept, correction_prompt);
}

#[laravel::test(app = app)]
async fn implementer_retries_lock_only_objectives(_app: Application) {
    use crate::retries::{self, RetryKind};
    let task = manual().await;
    let fake = fake("awake").await;
    dispatch_with_host(&fake.host(), task).await.unwrap();
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Accepted {
            terminal, run_id, ..
        },
        ..
    }) = &mut workflow.step
    else {
        panic!("expected a sent turn");
    };
    *terminal = true;
    let run = run_id.clone();
    store::save(task, &workflow).await.unwrap();
    change_brief(task, "Terminal turn").await;
    retries::schedule_failed_turn(task, &run, "failed", Utc::now())
        .await
        .unwrap();
    objectives_locked(task).await;
    change_brief(task, "Failed turn").await;
    assert!(retries::failed_turn_waits(task).await.unwrap());
    retries::unschedule_failed_turn(task).await.unwrap();
    retries::record(task, RetryKind::StalledTurn, "stalled", None)
        .await
        .unwrap();
    objectives_locked(task).await;
    change_brief(task, "Stalled turn").await;
    assert!(retries::pending_stalled_turn(task).await.unwrap());
}

#[laravel::test(app = app)]
async fn a_publication_locks_the_brief_even_before_the_operation_starts(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    change_brief(task, "At the review gate").await;
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    assert!(workflow.gate.is_some());
    let edit = json!({"brief": READY});
    workflow.publish_operation = Some(Uuid::now_v7());
    store::save(task, &workflow).await.unwrap();
    edit_refused(task, &edit, 409, "tasks.step_in_flight").await;
    workflow.publish_operation = None;
    workflow.gate = None;
    workflow.step = Step::Approved(sha(1));
    store::save(task, &workflow).await.unwrap();
    edit_refused(task, &edit, 409, "tasks.step_in_flight").await;
}

#[laravel::test(app = app)]
async fn a_combined_edit_waits_for_a_gate_and_refreshes_the_held_reviewer_prompt(
    _app: Application,
) {
    let task = manual().await;
    let fake = fake("awake").await;
    let edit = json!({
        "brief": READY,
        "objectives": [{"id": "test", "position": 1, "title": "Check the new checkout", "verify_note": "Check it"}],
    });
    dispatch_with_host(&fake.host(), task).await.unwrap();
    let refusal = tasks::update(task, &edit).await.unwrap_err();
    assert_eq!(
        (refusal.status, refusal.code),
        (409, "tasks.step_in_flight")
    );
    answer(task, &delivery_of(&sha(1))).await;
    store::workflow(task).await.unwrap().unwrap();
    record_check(task, Uuid::now_v7()).await.unwrap();
    let refusal = tasks::update(task, &edit).await.unwrap_err();
    assert_eq!(refusal.code, "tasks.step_in_flight", "a check runs");
    assert!(
        run_check_as(task, task_checks::Kind::Verification)
            .await
            .is_none()
    );

    // The held reviewer turn is written again for the task as it reads now.
    let shown = tasks::update(task, &edit).await.unwrap();
    assert_eq!(shown["manual_gate"], "implement_finished");
    let prompt = gate::held_prompt(task).await.unwrap().unwrap();
    assert!(prompt.contains("Check the new checkout"), "{prompt}");
    assert!(
        prompt.contains("It is broken.") && !prompt.contains("Fix checkout"),
        "{prompt}"
    );
    assert_eq!(
        shown["manual_gate_context"]["actions"],
        json!(["implement", "review"])
    );

    // A command the check never ran needs a commit that is checked with it.
    let mut other = edit.clone();
    other["objectives"][0]["verify_command"] = json!("cargo test");
    let shown = tasks::update(task, &other).await.unwrap();
    assert_eq!(
        shown["manual_gate_context"]["actions"],
        json!(["implement"])
    );
    assert_eq!(
        refused(&fake, task, json!({"action": "review"})).await,
        (409, "tasks.check_not_passed")
    );
    let recorded: Vec<_> = kinds(task)
        .await
        .into_iter()
        .map(|(kind, _)| kind)
        .collect();
    assert_eq!(recorded, ["brief_edit", "objective_edit", "objective_edit"]);

    // An autopilot task keeps its text once it started.
    set("UPDATE tasks SET mode = NULL WHERE id = ?1", task).await;
    assert_eq!(
        tasks::update(task, &edit).await.unwrap_err().code,
        "tasks.not_in_backlog"
    );
}

async fn idle_for(task: i64, minutes: i64) {
    let mut state = json!(store::workflow(task).await.unwrap().unwrap());
    state["gate"]["idle_since"] = json!(Utc::now() - TimeDelta::minutes(minutes));
    tasks_store::sql("UPDATE task_workflows SET state = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(state.to_string())
        .statement()
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn a_gate_parks_when_asked_or_after_ten_idle_minutes_and_a_wake_starts_the_time_again(
    _app: Application,
) {
    let task = manual().await;
    let fake = fake("awake").await;
    let host = fake.host();
    dispatch_with_host(&host, task).await.unwrap();
    let row = tasks::find(task).await.unwrap();
    assert_eq!(
        gate::check_park(&*host, &row).await.unwrap_err().code,
        "tasks.step_in_flight"
    );
    answer(task, &delivery_of(&sha(1))).await;
    assert!(
        run_check_as(task, task_checks::Kind::Verification)
            .await
            .is_none()
    );

    idle_for(task, 9).await;
    park::idle_gates().await.unwrap();
    assert!(!park::consider(&host, task).await.unwrap());
    assert_eq!(fake.power(), "awake");
    idle_for(task, 11).await;
    park::idle_gates().await.unwrap();
    super::park_tests::parked(&fake).await;
    assert_eq!(fake.power(), "asleep");
    assert_eq!(gate_of(task).await, "implement_finished", "the gate stays");
    assert_eq!(
        gate::check_park(&*host, &row).await.unwrap_err().code,
        "tasks.instance_asleep"
    );

    // An explicit wake sends nothing and gives the caller ten more minutes.
    wake::retry(task).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(count(&fake, "task_turn"), 1);
    assert!(!park::consider(&host, task).await.unwrap());

    gate::check_park(&*host, &row).await.unwrap();
    assert_eq!(park::asked(&host, task).await.unwrap(), INSTANCE);
    gate::record_park(task, Some("Waiting for a person."))
        .await
        .unwrap();
    assert_eq!(fake.power(), "asleep");
    assert_eq!(
        kinds(task).await,
        [("manual_park".into(), Some("Waiting for a person.".into()))]
    );

    // A step on a parked task wakes it first and then goes out; a second one meanwhile is refused.
    step(&fake, task, json!({"action": "review"}))
        .await
        .unwrap();
    assert_eq!(count(&fake, "task_turn"), 1);
    woken(&fake).await;
    assert_eq!(count(&fake, "task_turn"), 2);
}

async fn read_with_hub(host: &Fake, task: i64) -> Value {
    tasks::read(
        tasks::Reader {
            host,
            caller: &operator(),
        },
        task,
    )
    .await
    .unwrap()
}

async fn deferred_gate(fake: &Arc<Fake>, task: i64, code: &str) {
    let row = tasks::find(task).await.unwrap();
    published(&row).await;
    Box::pin(feedback_round(&fake.host(), &row)).await;
    wake::settled_claims().await;
    let shown = read_with_hub(fake, task).await;
    assert_eq!(shown["manual_gate"], "post_publish_attention");
    assert_eq!(shown["hub"]["instance_state"], "waking");
    assert_eq!(shown["wake_waiting"]["code"], code);
    assert!(!park::consider(&fake.host(), task).await.unwrap());
    assert!(tasks_store::wake_requested(task).await.unwrap());
}

async fn park_deferred_gate(fake: &Arc<Fake>, task: i64) {
    let host = fake.host();
    let row = tasks::find(task).await.unwrap();
    assert_eq!(gate::check_park(&*host, &row).await.unwrap(), INSTANCE);
    let response = lifecycle::park(Arc::clone(&host), task, None)
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let (id, _, _) = fake
        .operation_inputs()
        .into_iter()
        .find(|(_, kind, _)| kind == "tasks.park")
        .unwrap();
    let op = fake.settle(id).await.unwrap();
    assert_eq!(op.status, OperationStatus::Succeeded, "{op:?}");
    assert_eq!(
        fake.outputs.lock().unwrap()[&id],
        json!({"task_id": task, "instance_id": INSTANCE})
    );
    assert_eq!(count(fake, "instance_sleep_frozen"), 0);
    assert!(!tasks_store::wake_requested(task).await.unwrap());
    let shown = read_with_hub(fake, task).await;
    assert_eq!(shown["wake_waiting"], Value::Null);
    assert_eq!(shown["hub"]["instance_state"], "asleep");
    assert_eq!(shown["manual_gate"], "post_publish_attention");
    assert_eq!(kinds(task).await, [("manual_park".into(), None)]);
    assert_eq!(wake::reserved_nodes().await.unwrap(), Vec::<String>::new());
    assert_eq!(
        gate::check_park(&*host, &row).await.unwrap_err().code,
        "tasks.instance_asleep"
    );
    // A follow-up looking at the same gate must not request the wake again.
    dispatch_with_host(&host, task).await.unwrap();
    assert!(!tasks_store::wake_requested(task).await.unwrap());
}

#[laravel::test(app = app)]
async fn parking_a_deferred_gate_releases_linux_capacity_until_the_repair_step(_app: Application) {
    let task = manual().await;
    let fake = fake("asleep").await;
    deferred_wakes::slots(&fake, 1, 1);
    deferred_gate(&fake, task, orbit_extension::INSTANCE_TASK_CAPACITY_REACHED).await;
    assert_eq!(wake::reserved_nodes().await.unwrap(), ["dev"]);
    park_deferred_gate(&fake, task).await;

    deferred_wakes::slots(&fake, 1, 0);
    step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap();
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(count(&fake, "instance_wake"), 1);
    assert_eq!(count(&fake, "task_turn"), 1);
    assert!(fake.prompts.lock().unwrap()[0].contains("Handle an empty cart."));
}

#[laravel::test(app = app)]
async fn parking_a_deferred_gate_resumes_the_owners_queued_start(_app: Application) {
    let task = manual().await;
    let fake = fake("asleep").await;
    let sibling = deferred_wakes::another().await;
    owned_by_a_thread(task).await;
    owned_by_a_thread(sibling).await;
    set(
        "INSERT INTO instances (id, project_id, name) VALUES (?1, 1, 'other')",
        deferred_wakes::OTHER,
    )
    .await;
    deferred_gate(&fake, task, crate::owner::BUSY).await;
    let mut body = objectives("Tests pass.", "cargo test");
    body["project_id"] = json!(1);
    body["title"] = json!("Next");
    body["status"] = json!("todo");
    body["owner"] = json!({"environment_id": "env-1", "thread_id": "a"});
    let todo = tasks::create(None, &body).await.unwrap()["id"]
        .as_i64()
        .unwrap();
    lifecycle::starts_settled().await;
    assert_eq!(
        tasks::show(todo).await.unwrap()["start_waiting"]["code"],
        crate::owner::BUSY
    );
    // The sibling has parked. Only the outstanding gate wake now holds the owner's slot.
    set(
        "UPDATE instances SET power = 'asleep' WHERE id = ?1",
        deferred_wakes::OTHER,
    )
    .await;
    let next = tasks::find(todo).await.unwrap();
    assert_eq!(
        crate::owner::holder(&next, crate::owner::Asks::Start)
            .await
            .unwrap(),
        Some(task)
    );
    park_deferred_gate(&fake, task).await;
    lifecycle::starts_settled().await;
    for (id, _, _) in fake.operation_inputs() {
        fake.settle(id).await;
    }
    assert_eq!(fake.clone_calls(), 1);
    assert_ne!(
        tasks::show(todo).await.unwrap()["start_waiting"]["code"],
        crate::owner::BUSY
    );
}

#[laravel::test(app = app)]
async fn parking_a_deferred_gate_sleeps_an_instance_that_woke_elsewhere(_app: Application) {
    let task = manual().await;
    let fake = fake("asleep").await;
    deferred_wakes::slots(&fake, 1, 1);
    deferred_gate(&fake, task, orbit_extension::INSTANCE_TASK_CAPACITY_REACHED).await;
    *fake.power.lock().unwrap() = "awake";
    assert_eq!(park::asked(&fake.host(), task).await.unwrap(), INSTANCE);
    assert_eq!(count(&fake, "instance_sleep_frozen"), 1);
    assert_eq!(fake.power(), "asleep");
    assert!(!tasks_store::wake_requested(task).await.unwrap());
}

#[laravel::test(app = app)]
async fn parking_refuses_a_running_wake_a_teardown_and_a_wake_outside_a_gate(_app: Application) {
    let task = manual().await;
    let fake = fake("asleep").await;
    let host = fake.host();
    let row = tasks::find(task).await.unwrap();
    published(&row).await;
    tasks_store::request_wake(task, Utc::now()).await.unwrap();
    assert!(
        gate::parks(&*host, task, gate::ParkReason::Asked)
            .await
            .unwrap()
    );
    assert!(!gate::paused(task).await.unwrap());
    assert_eq!(
        gate::check_park(&*host, &row).await.unwrap_err().code,
        "tasks.step_in_flight"
    );

    let hold = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&hold));
    feedback_round(&host, &row).await;
    wake::settled_claims().await;
    assert!(gate::paused(task).await.unwrap());
    assert!(wake::running(&*host, task).await.unwrap().is_some());
    assert_eq!(
        gate::check_park(&*host, &row).await.unwrap_err().code,
        "tasks.step_in_flight"
    );
    hold.notify_one();
    woken(&fake).await;
    assert!(
        tasks_store::request_safety_wake(task, "cancel", Utc::now())
            .await
            .unwrap()
    );
    assert_eq!(
        gate::check_park(&*host, &row).await.unwrap_err().code,
        "tasks.step_in_flight"
    );
}

/// Red CI, requested changes and a conflict on the published pull request wake the task instance and pause.
#[laravel::test(app = app)]
async fn a_published_task_wakes_and_pauses_for_red_ci_and_then_repairs_on_a_step(
    _app: Application,
) {
    let task = manual().await;
    let row = tasks::find(task).await.unwrap();
    published(&row).await;
    let fake = fake("asleep").await;
    let host = fake.host();
    let red = GitHubFeedback {
        source: FeedbackSource::Checks(commit(HEAD)),
        body: "job `test` failed".into(),
        ..feedback()
    };
    assert_eq!(
        record_feedback(task, red).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    dispatch_feedback(&*host, task).await.unwrap();
    let refusal = step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "tasks.instance_waking");
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(count(&fake, "task_turn"), 0, "no repair starts by itself");
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["manual_gate"], "post_publish_attention");
    assert!(
        shown["manual_gate_context"]["detail"]
            .as_str()
            .unwrap()
            .contains("job `test` failed")
    );
    assert_eq!(
        shown["manual_gate_context"]["actions"],
        json!(["implement"])
    );

    step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap();
    assert!(fake.prompts.lock().unwrap()[0].contains("job `test` failed"));
    *fake.pull_text.lock().unwrap() = "Edited on GitHub".into();
    // Feedback that arrives during the round waits until the repair is approved, then opens the next gate.
    feedback_round(&host, &row).await;
    answer(task, &delivery_of(&sha(2))).await;
    assert!(run_check(task).await.is_none());
    assert_eq!(gate_of(task).await, Value::Null);
    publish::schedule(Arc::clone(&host), task);
    published_now(&fake, task, &sha(2)).await;
    answer(task, &approval_of(&sha(2))).await;
    observe_ci(task, &sha(2), CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(tasks::transaction(join(task, &sha(2), None)).await.unwrap());
    assert_eq!(*fake.pull_text.lock().unwrap(), "Edited on GitHub");
    assert!(
        !store::workflow(task)
            .await
            .unwrap()
            .unwrap()
            .preserve_pr_body
    );
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["manual_gate"], "post_publish_attention");
    assert!(
        shown["manual_gate_context"]["detail"]
            .as_str()
            .unwrap()
            .contains("Handle an empty cart.")
    );
}

#[laravel::test(app = app)]
async fn a_conflict_pauses_unless_the_caller_asked_for_the_round(_app: Application) {
    let task = manual().await;
    let row = tasks::find(task).await.unwrap();
    published(&row).await;
    let fake = fake("asleep").await;
    let host = fake.host();
    let implementer = store::agent_for(task, Role::Implementer).await.unwrap();
    let round = MergeRound {
        head: commit(HEAD),
        base: commit(BASE),
        base_branch: "main".into(),
    };
    tasks::transaction(begin_merge_round(
        task,
        implementer,
        round.clone(),
        Uuid::now_v7(),
        &crate::conflict::instruction(&round),
        crate::conflict::Source::Event,
    ))
    .await
    .unwrap();
    assert!(
        start_merge_round(&host, task, round.clone())
            .await
            .unwrap()
            .is_ok()
    );
    woken(&fake).await;
    assert_eq!(gate_of(task).await, "post_publish_attention");
    assert_eq!(
        count(&fake, "prepare_task_merge") + count(&fake, "task_turn"),
        0
    );
    step(
        &fake,
        task,
        json!({"action": "implement", "guidance": "Keep both headers."}),
    )
    .await
    .unwrap();
    let prompt = fake.prompts.lock().unwrap()[0].clone();
    assert!(
        prompt.contains("GitHub confirmed a merge conflict"),
        "{prompt}"
    );
    assert!(prompt.contains("Keep both headers."), "{prompt}");
}

#[laravel::test(app = app)]
async fn an_autopilot_task_takes_no_step_and_never_pauses(_app: Application) {
    let task = task_with_instance().await.id;
    assert!(prepare_start(task).await.unwrap());
    let fake = fake("awake").await;
    deliver(task, "deliver-1", &sha(1)).await;
    assert!(run_check(task).await.is_none());
    assert_eq!(gate_of(task).await, Value::Null);
    assert_eq!(
        refused(&fake, task, json!({"action": "review"})).await,
        (409, "tasks.not_manual")
    );
}

fn objectives(title: &str, command: &str) -> Value {
    json!({
        "brief": READY,
        "objectives": [{"id": "test", "position": 1, "title": title, "verify_command": command}],
    })
}

/// An objective keeps its ID and gets another command, so only the digest and the check know that it changed.
#[laravel::test(app = app)]
async fn a_changed_command_needs_a_new_check_before_a_publication_whatever_the_review_or_reason(
    _app: Application,
) {
    let task = manual().await;
    crate::check::set_command(1, &json!("cargo test"))
        .await
        .unwrap();
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    let exports = count(&fake, "export_task_branch");

    let shown = tasks::update(task, &objectives("Check checkout", "cargo test --test new"))
        .await
        .unwrap();
    assert_eq!(
        shown["manual_gate_context"]["actions"],
        json!(["implement"])
    );
    for body in [
        json!({"action": "publish"}),
        json!({"action": "publish", "override_reason": "It is fine."}),
    ] {
        assert_eq!(
            refused(&fake, task, body).await,
            (409, "tasks.check_not_passed")
        );
    }
    assert_eq!(count(&fake, "export_task_branch"), exports);

    // The next commit is checked with the new command, opens the draft PR, and advances once approved and green.
    step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap();
    answer(task, &delivery_of(&sha(2))).await;
    let passed = serde_json::from_value(
        json!({"exit_code": 0, "output": "ok", "objective_results": [
            {"id": "test", "status": "passed", "exit_code": 0, "output": "ok", "seconds": 0.1}
        ]}),
    );
    fake.check_results
        .lock()
        .unwrap()
        .push_back(Ok(passed.unwrap()));
    resume(&fake.host(), task).await.unwrap();
    fake.settle(fake.check_operations()[0]).await;
    let asked = &fake.check_calls.lock().unwrap()[0].objectives[0]
        .command
        .clone();
    assert_eq!(asked, "cargo test --test new");
    published_now(&fake, task, &sha(2)).await;
    answer(task, &approve_resolved(&sha(2), &["F1"])).await;
    observe_ci(task, &sha(2), CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(tasks::transaction(join(task, &sha(2), None)).await.unwrap());
    assert!(
        crate::merge::approval(task, &sha(2))
            .await
            .unwrap()
            .is_some()
    );
    set(
        "UPDATE tasks SET objectives = json_set(objectives, '$[0].verify_command', 'cargo test --test newer') WHERE id = ?1",
        task,
    )
    .await;
    assert!(
        crate::merge::approval(task, &sha(2))
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = app)]
async fn an_override_stands_only_for_the_objectives_it_was_given_for(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    step(
        &fake,
        task,
        json!({"action": "publish", "override_reason": "It is fine."}),
    )
    .await
    .unwrap();
    published_now(&fake, task, &sha(1)).await;
    let approved = || async { crate::merge::approval(task, &sha(1)).await.unwrap() };
    assert!(approved().await.is_some());
    set(
        "UPDATE tasks SET objectives = json_set(objectives, '$[0].verify_command', 'cargo test --test new') WHERE id = ?1",
        task,
    )
    .await;
    assert!(approved().await.is_none());
}

#[laravel::test(app = app)]
async fn checks_lock_objectives_and_review_also_locks_the_brief(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    deliver(task, "deliver-1", &sha(1)).await;
    assert!(
        pending_check(task)
            .await
            .unwrap()
            .unwrap()
            .operation
            .is_none()
    );
    objectives_locked(task).await;
    change_brief(task, "Before the check").await;
    let operation = Uuid::now_v7();
    record_check(task, operation).await.unwrap();
    objectives_locked(task).await;
    change_brief(task, "During the check").await;
    assert_eq!(
        pending_check(task).await.unwrap().unwrap().operation,
        Some(operation)
    );
    assert!(
        run_check_as(task, task_checks::Kind::Verification)
            .await
            .is_none()
    );
    assert!(
        gate::held_prompt(task)
            .await
            .unwrap()
            .unwrap()
            .contains("During the check")
    );

    fake.busy.lock().unwrap().push(task.to_string());
    let edit = objectives("Check checkout", "cargo test --test new");
    edit_refused(task, &edit, 409, "extension.busy").await;
    // An edit of nothing the task's steps are sent needs no lock.
    tasks::update(task, &json!({"owner": null})).await.unwrap();
    fake.busy.lock().unwrap().clear();

    change_brief(task, "Ready for review").await;
    step(&fake, task, json!({"action": "review"}))
        .await
        .unwrap();
    assert!(
        fake.prompts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Ready for review")
    );
    let brief = json!({"brief": READY});
    edit_refused(task, &brief, 409, "tasks.step_in_flight").await;
    objectives_locked(task).await;
    // A failed review resumes against the same brief and objectives.
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Accepted { terminal, .. },
        ..
    }) = &mut workflow.step
    else {
        panic!("expected a sent review");
    };
    *terminal = true;
    store::save(task, &workflow).await.unwrap();
    edit_refused(task, &brief, 409, "tasks.step_in_flight").await;
    objectives_locked(task).await;
}

async fn raw_state(task: i64) -> Value {
    let text = tasks_store::sql("SELECT state FROM task_workflows WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

async fn put_state(task: i64, state: &Value) {
    tasks_store::sql("UPDATE task_workflows SET state = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(state.to_string())
        .statement()
        .await
        .unwrap();
}

/// The saved state of `task` as the previous Hub reads it, without the fields that Hub does not know. Asserts that it
/// finds nothing there to send, check, publish or recover.
async fn held_by_previous_hub(task: i64) -> Value {
    let mut state = raw_state(task).await;
    for unknown in ["manual", "gate", "instruction"] {
        state.as_object_mut().unwrap().remove(unknown);
    }
    let seen = Workflow::decode(&state.to_string()).unwrap();
    assert!(seen.is_interactive_editing());
    assert!(matches!(
        seen.step,
        Step::InteractiveIdle {
            candidate: None,
            ..
        }
    ));
    assert!(seen.publication_candidate().is_none() && seen.publish_operation.is_none());
    assert!(seen.pending_check().is_none());
    let row = tasks::find(task).await.unwrap();
    assert_eq!(recovery(task, &seen, &row).await.unwrap(), Recovery::None);
    let mode = tasks_store::sql("SELECT mode FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten();
    assert_eq!(mode.as_deref(), Some("interactive"));
    state
}

/// A release that switches back holds a gated task, and the next upgrade finds it at its gate.
#[laravel::test(app = app)]
async fn a_rollback_holds_a_gated_task_and_the_next_upgrade_finds_its_gate(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    let host = fake.host();
    // Every step is out of the previous Hub's sight, not only one a gate holds.
    held_by_previous_hub(task).await;
    deliver(task, "deliver-1", &sha(1)).await;
    held_by_previous_hub(task).await;
    assert!(
        run_check_as(task, task_checks::Kind::Verification)
            .await
            .is_none()
    );
    held_by_previous_hub(task).await;
    step(&fake, task, json!({"action": "review"}))
        .await
        .unwrap();
    answer(task, &changes_on(&sha(1), "Rename the helper.")).await;
    let previous = held_by_previous_hub(task).await;
    let sent = count(&fake, "task_turn");

    // The previous Hub changed nothing: the rejection still waits at its gate.
    gate::adopt_all(&*host).await.unwrap();
    reconcile(&host).await.unwrap();
    assert_eq!(gate_of(task).await, "review_finished");
    assert!(!should_publish(task).await.unwrap());

    // It saved the task without what it does not know: the task waits for its caller, and publishes nothing.
    put_state(task, &previous).await;
    gate::adopt_all(&*host).await.unwrap();
    reconcile(&host).await.unwrap();
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["mode"], "manual");
    assert_eq!(shown["manual_gate"], "implement_finished");
    assert_eq!(
        shown["manual_gate_context"]["actions"],
        json!(["implement"])
    );
    assert_eq!(
        (
            count(&fake, "task_turn"),
            count(&fake, "export_task_branch")
        ),
        (sent, 0)
    );
    step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap();
    assert_eq!(count(&fake, "task_turn"), sent + 1);
}

/// `task` as the previous Hub left it in its edit loop, at `step` or where it is.
async fn in_edit_loop(task: i64, finished: Option<Commit>, step: Option<Step>) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    workflow.gate = None;
    workflow.interactive = Some(InteractiveWorkflow {
        turns: 1,
        finished_commit: finished,
        ..InteractiveWorkflow::default()
    });
    if let Some(step) = step {
        workflow.step = step;
    }
    store::save(task, &workflow).await.unwrap();
}

async fn idle_step(task: i64, delivered: Option<&Commit>) -> Step {
    let agent_id = store::agent_for(task, Role::Implementer).await.unwrap();
    let candidate = match delivered {
        Some(commit) => {
            let delivery: crate::receipt::Delivery =
                serde_json::from_value(delivery_of(commit)).unwrap();
            let handoff =
                store::handoff(task, task, agent_id, "loop", Receipt::Delivery(&delivery))
                    .await
                    .unwrap();
            Some(InteractiveCandidate {
                handoff,
                commit: commit.clone(),
            })
        }
        None => None,
    };
    Step::InteractiveIdle {
        agent_id,
        candidate,
    }
}

#[laravel::test(app = app)]
async fn an_edit_loop_with_a_delivery_is_checked_and_advances_to_draft_review(_app: Application) {
    let task = manual().await;
    crate::check::set_command(1, &json!("cargo test"))
        .await
        .unwrap();
    let fake = fake("awake").await;
    let host = fake.host();
    let step_at = idle_step(task, Some(&sha(1))).await;
    in_edit_loop(task, None, Some(step_at)).await;
    gate::adopt_all(&*host).await.unwrap();
    reconcile(&host).await.unwrap();
    // The Hub itself started the check of the accepted delivery.
    let checks = fake.check_operations();
    assert_eq!(checks.len(), 1);
    fake.settle(checks[0]).await;
    assert_eq!(gate_of(task).await, Value::Null);
    published_now(&fake, task, &sha(1)).await;
    assert!(
        draft(task)
            .await
            .unwrap()
            .is_some_and(|d| d.head == sha(1) && !d.ready)
    );
    assert_eq!(count(&fake, "task_turn"), 1);
}

#[laravel::test(app = app)]
async fn an_edit_loop_moves_to_the_gates_with_whatever_it_is_at(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    let host = fake.host();
    // A turn under way goes on, and its delivery ends at a gate when the check is unconfigured.
    dispatch_with_host(&host, task).await.unwrap();
    in_edit_loop(task, None, None).await;
    gate::adopt_all(&*host).await.unwrap();
    answer(task, &delivery_of(&sha(1))).await;
    assert!(
        run_check_as(task, task_checks::Kind::Verification)
            .await
            .is_none()
    );
    assert_eq!(gate_of(task).await, "implement_finished");

    // A finished loop keeps its verdict: the approval still goes out, as its caller asked with `task:finish`.
    step(&fake, task, json!({"action": "review"}))
        .await
        .unwrap();
    answer(task, &approval_of(&sha(1))).await;
    in_edit_loop(task, Some(sha(1)), None).await;
    gate::adopt_all(&*host).await.unwrap();
    let adopted = store::workflow(task).await.unwrap().unwrap();
    assert!(adopted.interactive.is_none() && adopted.gate.is_none());
    assert!(matches!(&adopted.step, Step::Approved(commit) if *commit == sha(1)));
    assert!(should_publish(task).await.unwrap());

    // A follow-up Conn never acknowledged stays with `task:turn`, whose caller alone has its text.
    let id = store::agent_for(task, Role::Implementer).await.unwrap();
    let mut workflow = queue(
        &tasks::find(task).await.unwrap(),
        Role::Implementer,
        None,
        "Work",
    )
    .await
    .unwrap();
    if let Step::Agent(ActiveAgent {
        turn: Turn::Pending { prompt, .. },
        ..
    }) = &mut workflow.step
    {
        *prompt = None;
    }
    in_edit_loop(task, None, Some(workflow.step)).await;
    gate::adopt_all(&*host).await.unwrap();
    assert!(
        store::workflow(task)
            .await
            .unwrap()
            .unwrap()
            .interactive
            .is_some()
    );

    // An annotation batch's task keeps its loop.
    in_edit_loop(
        task,
        None,
        Some(Step::InteractiveIdle {
            agent_id: id,
            candidate: None,
        }),
    )
    .await;
    crate::annotation::created_for_test(task).await;
    gate::adopt_all(&*host).await.unwrap();
    let kept = store::workflow(task).await.unwrap().unwrap();
    assert!(kept.is_interactive_editing() && kept.gate.is_none());
}

/// Binds `task` to a thread, which is told so.
async fn owned_by_a_thread(task: i64) {
    set(
        "UPDATE tasks SET owner_environment_id = 'env-1', owner_thread_id = 'a' WHERE id = ?1",
        task,
    )
    .await;
    tasks::transaction(changed(task)).await.unwrap();
}

/// The Hub's record of the task instance, whose power the fake's sleeps and wakes change.
async fn instance_row() {
    set(
        "INSERT INTO instances (id, project_id, name, branch) VALUES (?1, 1, 'task-1-copy', 'task-1-copy')",
        INSTANCE,
    )
    .await;
}

/// The check of the task's delivery passes, and the Hub commits that on its own, as `check_finished` does.
async fn check_passes(task: i64) {
    assert!(run_check(task).await.is_none());
    tasks::transaction(changed(task)).await.unwrap();
    crate::deliveries::settled().await;
}

/// How often the owner was told of a gate after publication, once every send has ended.
async fn attention_told(fake: &Fake) -> usize {
    crate::deliveries::settled().await;
    let events = fake.deliveries.lock().unwrap();
    let gate = orbit_proto::conn::TaskEventKind::PostPublishAttention;
    events
        .iter()
        .filter(|event| event.event_kind == gate && event.wake)
        .count()
}

/// Feedback that waited for the publication opens the next gate while the task instance is awake, so no wake follows that
/// could tell the owner later.
#[laravel::test(app = app)]
async fn waiting_feedback_tells_the_owner_of_an_awake_task_when_it_opens_the_gate(
    _app: Application,
) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    record_feedback(task, feedback()).await.unwrap();
    assert_eq!(gate_of(task).await, "review_finished");
    step(
        &fake,
        task,
        json!({"action": "publish", "override_reason": "Ship the fix."}),
    )
    .await
    .unwrap();
    published_now(&fake, task, &sha(1)).await;
    assert_eq!(gate_of(task).await, "post_publish_attention");
    assert_eq!(fake.power(), "awake");
    assert_eq!(attention_told(&fake).await, 1);
}

/// The Hub stopped between the publication and the gate: its start opens the gate and tells the owner.
#[laravel::test(app = app)]
async fn a_restart_that_opens_the_gate_for_waiting_feedback_tells_the_owner(_app: Application) {
    let task = manual().await;
    published(&tasks::find(task).await.unwrap()).await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    feedback::append(task, "review:5", "Handle an empty cart.")
        .await
        .unwrap();
    reconcile(&fake.host()).await.unwrap();
    assert_eq!(gate_of(task).await, "post_publish_attention");
    assert_eq!(attention_told(&fake).await, 1);
}

fn red_ci(head: &Commit) -> GitHubFeedback {
    GitHubFeedback {
        source: FeedbackSource::Checks(head.clone()),
        body: "job `test` failed".into(),
        ..feedback()
    }
}

async fn recovers(task: i64, head: &Commit) -> bool {
    assert!(red_ci_recovery(task).await.unwrap().unwrap().recoverable);
    tasks::transaction(recover_green_rerun(task, head, PullDraftState::Ready))
        .await
        .unwrap()
}

/// Feedback that waited behind the CI gate opens the next gate once the rerun is green, on an awake task instance.
#[laravel::test(app = app)]
async fn a_green_rerun_takes_up_the_feedback_that_waited_at_its_gate(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    let host = fake.host();
    unconfigured_reviewed(&fake, task, 1, &approval_of(&sha(1))).await;
    publish::schedule(Arc::clone(&host), task);
    published_now(&fake, task, &sha(1)).await;
    super::park_tests::parked(&fake).await;
    let sent = count(&fake, "task_turn");
    record_feedback(task, red_ci(&sha(1))).await.unwrap();
    record_feedback(task, feedback()).await.unwrap();
    assert!(recovers(task, &sha(1)).await);
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["manual_gate"], "post_publish_attention");
    assert!(
        shown["manual_gate_context"]["detail"]
            .as_str()
            .unwrap()
            .contains("Handle an empty cart.")
    );
    dispatch_with_host(&host, task).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(count(&fake, "task_turn"), sent);
    step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap();
    assert!(
        fake.prompts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("Handle an empty cart.")
    );
}

#[laravel::test(app = app)]
async fn a_green_rerun_restores_a_commit_published_over_its_review(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    unconfigured_reviewed(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    step(
        &fake,
        task,
        json!({"action": "publish", "override_reason": "It is fine."}),
    )
    .await
    .unwrap();
    published_now(&fake, task, &sha(1)).await;
    record_feedback(task, red_ci(&sha(1))).await.unwrap();
    assert_eq!(gate_of(task).await, "post_publish_attention");
    assert!(recovers(task, &sha(1)).await);
    let restored = store::workflow(task).await.unwrap().unwrap();
    assert!(!restored.preserve_pr_body);
    assert_eq!(gate_of(task).await, Value::Null);
    assert!(repair_allows_merge(task, &sha(1)).await.unwrap());
    assert_eq!(
        tasks::find(task).await.unwrap().status,
        "waiting_for_review"
    );
}

/// A gate whose task status is `waiting_for_review` still names the gate on `task:start` rather than another refusal.
#[laravel::test(app = app)]
async fn a_start_at_an_approved_gate_names_the_gate(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    set(
        "UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1",
        task,
    )
    .await;
    assert_eq!(
        tasks::find(task).await.unwrap().status,
        "waiting_for_review"
    );
    let start = || async {
        lifecycle::start(fake.host(), task, lifecycle::Start::parse(b"").unwrap()).await
    };
    assert_eq!(start().await.unwrap_err().code, "tasks.manual_gate");
    // A wake that failed at the gate is still started again.
    crate::flag_attention(task, AttentionReason::WakeFailed, None)
        .await
        .unwrap();
    assert!(start().await.is_ok());
}

/// A title or note changes no command, so the check still covers the commit. Nobody reviewed it for the new text.
#[laravel::test(app = app)]
async fn an_override_needs_a_review_of_the_objectives_as_they_are(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    let with = |title: &str, note: &str| json!({"brief": READY, "objectives": [{"id": "test", "position": 1, "title": title, "verify_note": note}]});
    let before = tasks::find(task).await.unwrap().objectives.unwrap();
    let (title, note) = (
        before[0].title.clone(),
        before[0].verify_note.clone().unwrap(),
    );
    let publish = json!({"action": "publish", "override_reason": "It is fine."});
    for edit in [
        with("Check the new checkout", &note),
        with(&title, "Look at the cart too."),
    ] {
        let shown = tasks::update(task, &edit).await.unwrap();
        assert_eq!(
            shown["manual_gate_context"]["actions"],
            json!(["implement"])
        );
        for body in [json!({"action": "publish"}), publish.clone()] {
            assert_eq!(
                refused(&fake, task, body).await,
                (409, "tasks.review_outdated")
            );
        }
    }
    // An override recorded for the new text still approves nothing.
    let now = tasks::find(task).await.unwrap().objectives.unwrap();
    let handoff = raw_state(task).await["gate"]["review"]["handoff"].as_i64();
    assert!(handoff.is_some());
    interventions::record(
        task,
        interventions::Kind::ReviewOverride,
        interventions::Subject {
            commit: Some(&sha(1)),
            handoff,
            objectives: Some(&carry::digest(&now).unwrap()),
            ..interventions::Subject::default()
        },
    )
    .await
    .unwrap();
    let approved = || async { crate::merge::approval(task, &sha(1)).await.unwrap() };
    assert!(approved().await.is_none());

    // The text the reviewer assessed can be put back, and then its findings can be overridden.
    let shown = tasks::update(task, &with(&title, &note)).await.unwrap();
    assert_eq!(
        shown["manual_gate_context"]["actions"],
        json!(["implement", "publish"])
    );
    let outcome = step(&fake, task, publish).await.unwrap();
    assert_eq!(outcome["overrides_review"], true);
    assert!(approved().await.is_some());
}

#[laravel::test(app = app)]
async fn an_idle_edit_loop_accepts_brief_changes_even_while_a_delivery_waits_for_finish(
    _app: Application,
) {
    let task = manual().await;
    let _fake = fake("awake").await;
    crate::annotation::created_for_test(task).await;
    let edit = objectives("Check checkout", "cargo test --test new");
    let delivered = idle_step(task, Some(&sha(1))).await;
    in_edit_loop(task, None, Some(delivered)).await;
    objectives_locked(task).await;
    change_brief(task, "Waiting for finish").await;
    let idle = idle_step(task, None).await;
    in_edit_loop(task, None, Some(idle)).await;
    change_brief(task, "Idle without a delivery").await;
    tasks::update(task, &edit).await.unwrap();
}

/// When Conn reports the end of the follow-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    BeforeReplay,
    AfterReplay,
}

/// A follow-up of the previous Hub that Conn never acknowledged is sent again with `task:turn`. Its delivery ends the edit
/// loop while the Hub runs, so no recovery comes by to start the check.
async fn replayed_follow_up(ended: Ended) {
    let task = manual().await;
    crate::check::set_command(1, &json!("cargo test"))
        .await
        .unwrap();
    let fake = fake("awake").await;
    let host = fake.host();
    dispatch_with_host(&host, task).await.unwrap();
    let idle = idle_step(task, None).await;
    in_edit_loop(task, None, Some(idle)).await;
    let request = Uuid::new_v4();
    *fake.turn_refusal.lock().unwrap() =
        Some(Refusal::new(503, "conn.unavailable", "No acknowledgement."));
    interactive_turn(&host, task, edit(request))
        .await
        .unwrap_err();
    *fake.turn_refusal.lock().unwrap() = None;
    gate::adopt_all(&*host).await.unwrap();
    assert!(raw_state(task).await["interactive"].is_object());

    let thread = thread_of(task).await;
    let receipt = ReceiptFile::Present(delivery_of(&sha(1)).to_string());
    let id = request.to_string();
    let receipts = [(id.as_str(), receipt)];
    let end = || end_turn(&fake, &thread, "run-3", &receipts);
    if ended == Ended::BeforeReplay {
        end().await;
        assert_eq!(fake.check_operations(), Vec::<Uuid>::new());
    }
    interactive_turn(&host, task, edit(request)).await.unwrap();
    if ended == Ended::AfterReplay {
        end().await;
    }
    let state = store::workflow(task).await.unwrap().unwrap();
    assert!(state.interactive.is_none() && state.setup_recoveries.is_none());
    let checks = fake.check_operations();
    assert_eq!(checks.len(), 1, "{ended:?}");
    fake.settle(checks[0]).await;
    assert_eq!(gate_of(task).await, Value::Null);
    published_now(&fake, task, &sha(1)).await;
    assert!(
        draft(task)
            .await
            .unwrap()
            .is_some_and(|d| d.head == sha(1) && !d.ready)
    );
}

#[laravel::test(app = app)]
async fn a_replayed_follow_up_that_had_delivered_starts_its_check(_app: Application) {
    replayed_follow_up(Ended::BeforeReplay).await;
}

#[laravel::test(app = app)]
async fn a_replayed_follow_up_that_delivers_later_starts_its_check(_app: Application) {
    replayed_follow_up(Ended::AfterReplay).await;
}

#[laravel::test(app = app)]
async fn unbinding_at_a_review_gate_refuses_implement_step(_app: Application) {
    let task = manual().await;
    let fake = fake("awake").await;
    draft_rejected(&fake, task, 1, &changes_on(&sha(1), "Rename the helper.")).await;
    assert_eq!(gate_of(task).await, "review_finished");

    tasks::update(task, &json!({"owner": Value::Null}))
        .await
        .unwrap();
    assert_eq!(
        refused(&fake, task, json!({"action": "implement"})).await,
        (409, "tasks.owner_required")
    );
    assert_eq!(gate_of(task).await, "review_finished");
}

/// An event the owner was sent: the kind its key keeps, the wake bit, and the role, thread and run of the turn it names.
type Told = (String, bool, Option<(String, String, String)>);

/// The events the owner was sent since the last look.
async fn owner_events(fake: &Fake) -> Vec<Told> {
    crate::deliveries::settled().await;
    std::mem::take(&mut *fake.deliveries.lock().unwrap())
        .into_iter()
        .map(|event| {
            let kind = event.event_key.rsplit_once(':').unwrap().1.to_owned();
            let agent = event.task.active_agent;
            (
                kind,
                event.wake,
                agent.map(|agent| {
                    assert_eq!(agent.environment_id, "env");
                    (agent.role, agent.thread_id, agent.run_id)
                }),
            )
        })
        .collect()
}

/// The turns the real dispatch has accepted: the implementer, the reviewer and the correction are each told once and
/// silently, the review gate does not wake again for the turn Conn reports, and a failed check still does.
#[laravel::test(app = app)]
async fn every_accepted_turn_of_a_manual_task_reaches_its_owner_once(_app: Application) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    owner_events(&fake).await;
    let turns = |events: &[Told]| {
        let mut runs: Vec<_> = events.iter().filter_map(|event| event.2.clone()).collect();
        runs.dedup();
        runs
    };

    dispatch_with_host(&fake.host(), task).await.unwrap();
    let events = owner_events(&fake).await;
    assert!(
        events
            .iter()
            .all(|event| event.0 == "state_changed" && !event.1),
        "{events:?}"
    );
    let implementer = turns(&events);
    assert_eq!(implementer.len(), 1, "{events:?}");
    assert_eq!(implementer[0].0, "implementer");

    answer(task, &delivery_of(&sha(1))).await;
    check_passes(task).await;
    let events = owner_events(&fake).await;
    assert_eq!(
        events.last().unwrap(),
        &("implement_finished".to_owned(), true, None),
        "the check's own news, besides the turn's end from Conn"
    );
    assert!(tasks::find(task).await.unwrap().attention.is_none());
    assert_eq!(gate_of(task).await, Value::Null, "nothing pauses");
    publish::schedule(fake.host(), task);
    published_now(&fake, task, &sha(1)).await;
    let events = owner_events(&fake).await;
    let order: Vec<_> = events
        .iter()
        .filter(|event| event.1)
        .map(|event| event.0.as_str())
        .collect();
    assert_eq!(order, ["pr_published"], "{events:?}");
    let reviewer = turns(&events);
    assert_eq!(reviewer.len(), 1, "{events:?}");
    assert_eq!(reviewer[0].0, "reviewer");
    assert!(reviewer[0].1.starts_with(orbit_proto::rpc::REVIEW_THREAD));

    answer(task, &changes_on(&sha(1), "Rename the helper.")).await;
    assert!(
        !tasks::transaction(return_findings(task, &sha(1), None))
            .await
            .unwrap()
    );
    assert_eq!(gate_of(task).await, "review_finished");
    let events = owner_events(&fake).await;
    assert_eq!(
        events.last().unwrap(),
        &("review_finished".to_owned(), false, None)
    );
    assert!(
        events.iter().all(|event| !event.1 && event.2.is_none()),
        "{events:?}"
    );

    step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap();
    let events = owner_events(&fake).await;
    assert!(events.iter().all(|event| !event.1), "{events:?}");
    let correction = turns(&events);
    assert_eq!(correction.len(), 1, "{events:?}");
    assert_eq!(correction[0].1, implementer[0].1, "the same conversation");
    assert_ne!(correction[0].2, implementer[0].2, "another run");

    // A run that failed in Conn is told from there; the Hub only syncs the state.
    let Some((agent, run)) =
        store::workflow(task)
            .await
            .unwrap()
            .and_then(|workflow| match workflow.step {
                Step::Agent(ActiveAgent {
                    id,
                    turn: Turn::Accepted { run_id, .. },
                    ..
                }) => Some((id, run_id)),
                _ => None,
            })
    else {
        panic!("the correction runs")
    };
    assert_eq!(run, correction[0].2);
    let failure = TurnFailure::only(TurnFailureReason::Fatal);
    assert!(
        failed_turn::end_run(task, &failure, None, Utc::now(), Utc::now())
            .await
            .unwrap(),
        "agent {agent} stopped"
    );
    assert_eq!(
        owner_events(&fake).await,
        [("turn_failed".to_owned(), false, None)]
    );
}

/// Conn does not answer the next delivery.
fn unanswered(fake: &Fake) {
    let reply = orbit_proto::rpc::TaskDeliverReply::Retryable {
        code: "conn.unavailable".into(),
        message: String::new(),
    };
    fake.delivery_replies.lock().unwrap().push_back(reply);
}

/// Dispatches the pending turn while Conn takes the prompt and its answer gets lost. The run hands in `receipt` and settles
/// before the Hub asks again. Answers the turn that a repeated request then names.
async fn lost_reply(fake: &Arc<Fake>, task: i64, receipt: &Value) -> (String, String) {
    let lost = Refusal::new(503, "conn.timeout", "Lost reply.");
    *fake.turn_refusal.lock().unwrap() = Some(lost);
    dispatch_with_host(&fake.host(), task).await.unwrap();
    *fake.turn_refusal.lock().unwrap() = None;
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("an agent turn waits")
    };
    let Turn::Pending { request_id, .. } = &active.turn else {
        panic!("its answer is lost")
    };
    let handoff = request_id.to_string();
    let request = fake.request_ids.lock().unwrap().last().unwrap().to_string();
    let thread = if active.candidate.is_some() {
        format!("{}{request}", orbit_proto::rpc::REVIEW_THREAD)
    } else {
        format!("thread-{request}")
    };
    let run = format!("run-{}", count(fake, "task_turn") + 1);
    let receipt = ReceiptFile::Present(receipt.to_string());
    fake.receipts.lock().unwrap().insert(handoff, receipt);
    let settled = Observation {
        event_id: format!("settled-{run}"),
        event: Event::WorkSettled {
            run_id: run.clone(),
        },
        ..finished(&thread, &run)
    };
    for event in [finished(&thread, &run), settled] {
        observe(fake.host(), &event).await.unwrap();
    }
    let workflow = store::workflow(task).await.unwrap().unwrap();
    assert!(
        matches!(&workflow.step, Step::Agent(ActiveAgent { turn: Turn::Pending { buffered, .. }, .. }) if buffered.len() == 2)
    );
    (thread, run)
}

/// Conn ran a turn whose acceptance the Hub heard only after its end. The owner is told that turn all the same, once and
/// before what came of it, so that Conn attaches it and wakes the owner for its end.
#[laravel::test(app = app)]
async fn a_turn_that_ended_before_its_acceptance_was_heard_is_told_first(_app: Application) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    instance_row().await;
    answers_history(&fake);
    let (thread, run) = lost_reply(&fake, task, &delivery_of(&sha(1))).await;
    let told = owner_events(&fake).await;
    assert!(told.iter().all(|event| event.2.is_none()), "{told:?}");
    // A delivery that Conn does not answer goes out again as it was, before what came of the turn.
    unanswered(&fake);
    dispatch_with_host(&fake.host(), task).await.unwrap();
    checked_and_told(&fake, task, "implement_finished").await;
    let sent = fake.deliveries.lock().unwrap()[..2].to_vec();
    assert_eq!(json!(sent[0]), json!(sent[1]));
    let turns =
        |events: &[Told]| -> Vec<_> { events.iter().filter_map(|event| event.2.clone()).collect() };
    let wakes = |events: &[Told]| -> Vec<String> {
        let wakes = events.iter().filter(|event| event.1);
        wakes.map(|event| event.0.clone()).collect()
    };
    let told = owner_events(&fake).await;
    let implementer = ("implementer".to_owned(), thread, run);
    assert_eq!(turns(&told), [implementer.clone(), implementer]);
    assert_eq!(told[0].0, "state_changed");
    assert_eq!(wakes(&told), ["implement_finished"], "{told:?}");
    // Another dispatch and another change tell neither again.
    dispatch_with_host(&fake.host(), task).await.unwrap();
    tasks::transaction(changed(task)).await.unwrap();
    let told = owner_events(&fake).await;
    assert!(
        told.iter().all(|event| !event.1 && event.2.is_none()),
        "{told:?}"
    );

    // The same for a reviewer. Its end opens a gate, and Conn has the wake for it.
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.timeout", "Lost reply."));
    step(&fake, task, json!({"action": "review"}))
        .await
        .unwrap();
    let verdict = changes_on(&sha(1), "Rename the helper.");
    let (thread, run) = lost_reply(&fake, task, &verdict).await;
    let told = owner_events(&fake).await;
    assert_eq!(turns(&told), [], "{told:?}");
    dispatch_with_host(&fake.host(), task).await.unwrap();
    checked_and_told(&fake, task, "review_finished").await;
    let told = owner_events(&fake).await;
    assert_eq!(turns(&told), [("reviewer".to_owned(), thread, run)]);
    assert_eq!(wakes(&told), [""; 0], "{told:?}");
    assert_eq!(told.last().unwrap().0, "review_finished");
}

/// Waits until `task` is at gate `kind` and its owner was told everything.
async fn checked_and_told(fake: &Fake, task: i64, kind: &str) {
    for _ in 0..400 {
        if gate_of(task).await == kind {
            crate::deliveries::settled().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("no gate {kind}: {:?}", fake.calls());
}

/// The reviewer's end opens the gate without a wake, as Conn wakes the owner with its summary. The gate parks and somebody
/// wakes the task instance for it: that the task is ready for a step is the Hub's own news, told once per wake.
#[laravel::test(app = app)]
async fn a_review_gate_that_wakes_again_tells_its_owner_once(_app: Application) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    let host = fake.host();
    instance_row().await;
    answers_history(&fake);
    dispatch_with_host(&host, task).await.unwrap();
    answer(task, &delivery_of(&sha(1))).await;
    check_passes(task).await;
    publish::schedule(fake.host(), task);
    published_now(&fake, task, &sha(1)).await;
    let reviewer = owner_events(&fake).await.last().unwrap().2.clone().unwrap();
    assert_eq!(reviewer.0, "reviewer");
    answer(task, &changes_on(&sha(1), "Rename the helper.")).await;
    assert!(
        !tasks::transaction(return_findings(task, &sha(1), None))
            .await
            .unwrap()
    );
    let told = owner_events(&fake).await;
    assert_eq!(
        told.last().unwrap(),
        &("review_finished".to_owned(), false, None)
    );
    assert!(told.iter().all(|event| !event.1), "{told:?}");

    for round in 1..=2 {
        idle_for(task, 11).await;
        park::idle_gates().await.unwrap();
        super::park_tests::parked(&fake).await;
        let noted =
            async || json!(store::workflow(task).await.unwrap())["gate"]["wake_notice"].clone();
        for _ in 0..400 {
            if noted().await == "pending" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        crate::deliveries::settled().await;
        let parked = std::mem::take(&mut *fake.deliveries.lock().unwrap());
        assert!(parked.iter().all(|event| !event.wake), "{parked:?}");
        let ended = results(&parked);
        assert_eq!(
            ended.iter().filter(|ended| ended.0 == reviewer.2).count(),
            usize::from(round == 1),
            "the summary comes once: {ended:?}"
        );

        // Conn answers the first send not at all, and gets the same event again.
        unanswered(&fake);
        wake::retry(task).await.unwrap();
        woken(&fake).await;
        assert_eq!(fake.power(), "awake");
        assert_eq!(gate_of(task).await, "review_finished", "no step was taken");
        crate::deliveries::settled().await;
        crate::deliveries::returned(&["env-1".into()])
            .await
            .unwrap();
        crate::deliveries::settled().await;
        tasks::transaction(changed(task)).await.unwrap();
        crate::deliveries::settled().await;
        let told = std::mem::take(&mut *fake.deliveries.lock().unwrap());
        let wakes: Vec<_> = told.iter().filter(|event| event.wake).collect();
        assert_eq!(wakes.len(), 2, "one event, sent twice: {told:?}");
        assert_eq!(json!(wakes[0]), json!(wakes[1]));
        assert!(wakes[0].event_key.ends_with(":review_finished"));
        let summary = wakes[0].task.summary.as_deref().unwrap();
        assert!(
            summary.contains("Its task instance is now awake and ready for task:step."),
            "{summary}"
        );
    }
}

#[laravel::test(app = app)]
async fn post_publish_attention_keeps_a_thirty_minute_idle_window_before_parking(
    _app: Application,
) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let row = tasks::find(task).await.unwrap();
    published(&row).await;
    let fake = fake("awake").await;
    let host = fake.host();
    set(
        "INSERT INTO instances (id, project_id, node, power) VALUES (?1, 1, (SELECT id FROM nodes WHERE name = 'dev'), 'awake')",
        INSTANCE,
    )
    .await;
    Box::pin(feedback_round(&host, &row)).await;
    assert_eq!(gate_of(task).await, "post_publish_attention");
    assert_eq!(fake.power(), "awake");

    // Past the 10-minute default gate timeout (and a 15-minute check-in), post_publish_attention stays awake.
    for minutes in [15, 29] {
        idle_for(task, minutes).await;
        park::idle_gates().await.unwrap();
        park::settled().await;
        assert!(!park::consider(&host, task).await.unwrap());
        assert_eq!(fake.power(), "awake", "should stay awake at {minutes}m");
    }

    // Past 30 minutes idle, it reclaims the slot cleanly while keeping the gate.
    idle_for(task, 31).await;
    park::idle_gates().await.unwrap();
    super::park_tests::parked(&fake).await;
    assert_eq!(fake.power(), "asleep");
    assert_eq!(gate_of(task).await, "post_publish_attention");

    // Explicit task:park still parks immediately once awake again.
    wake::retry(task).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(park::asked(&host, task).await.unwrap(), INSTANCE);
    assert_eq!(fake.power(), "asleep");
}

#[laravel::test(app = app)]
async fn sleeping_gate_offers_step_in_available_actions_and_deferred_wake_notifies_when_awake(
    _app: Application,
) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("asleep").await;
    let host = fake.host();
    set(
        "INSERT INTO instances (id, project_id, node, power) VALUES (?1, 1, (SELECT id FROM nodes WHERE name = 'dev'), 'asleep')",
        INSTANCE,
    )
    .await;
    deferred_wakes::slots(&fake, 1, 1);
    deferred_gate(&fake, task, orbit_extension::INSTANCE_TASK_CAPACITY_REACHED).await;

    // Initial delivery notified the owner while asleep and deferred.
    assert_eq!(attention_told(&fake).await, 1);
    let first_summary = fake
        .deliveries
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|event| event.event_kind == orbit_proto::conn::TaskEventKind::PostPublishAttention)
        .and_then(|event| event.task.summary.clone())
        .unwrap();
    assert!(
        first_summary.contains("Orbit is waking it"),
        "{first_summary}"
    );

    // While waking, step is refused and omitted from available_actions.
    let while_waking = read_with_hub(&fake, task).await;
    assert_eq!(while_waking["hub"]["instance_state"], "waking");
    let waking_actions = while_waking["hub"]["available_actions"].as_array().unwrap();
    assert!(!waking_actions.contains(&json!("step")), "{while_waking}");
    assert!(!waking_actions.contains(&json!("wake")), "{while_waking}");

    // Capacity frees up and Hub auto-wakes the deferred gate: the owner gets a waking follow-up.
    *fake.used_task_slots.lock().unwrap() = 0;
    crate::queue::wake_linux(&host).await;
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(attention_told(&fake).await, 2);
    let wake_summary = fake
        .deliveries
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|event| event.event_kind == orbit_proto::conn::TaskEventKind::PostPublishAttention)
        .and_then(|event| event.task.summary.clone())
        .unwrap();
    assert!(
        wake_summary.contains("Its task instance is now awake and ready for task:step."),
        "{wake_summary}"
    );

    // Once awake, available_actions offers step.
    let while_awake = read_with_hub(&fake, task).await;
    assert_eq!(while_awake["hub"]["instance_state"], "awake");
    assert!(
        while_awake["hub"]["available_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("step")),
        "{while_awake}"
    );

    // After idle parking, asleep gate with wake_waiting: null still offers both step and wake.
    idle_for(task, 31).await;
    park::idle_gates().await.unwrap();
    super::park_tests::parked(&fake).await;
    let while_asleep = read_with_hub(&fake, task).await;
    assert_eq!(while_asleep["hub"]["instance_state"], "asleep");
    assert_eq!(while_asleep["wake_waiting"], Value::Null);
    let asleep_actions = while_asleep["hub"]["available_actions"].as_array().unwrap();
    assert!(asleep_actions.contains(&json!("step")), "{while_asleep}");
    assert!(asleep_actions.contains(&json!("wake")), "{while_asleep}");
    assert!(asleep_actions.contains(&json!("cancel")), "{while_asleep}");

    // Submitting task:step directly while asleep on a full node records the step and queues wake_waiting.
    deferred_wakes::slots(&fake, 1, 1);
    step(&fake, task, json!({"action": "implement"}))
        .await
        .unwrap();
    wake::settled_claims().await;
    let queued = read_with_hub(&fake, task).await;
    assert_eq!(queued["manual_gate"], Value::Null);
    assert_eq!(queued["hub"]["instance_state"], "waking");
    assert_eq!(
        queued["wake_waiting"]["code"],
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED
    );
}

#[laravel::test(app = app)]
async fn unowned_implement_only_gate_omits_step_from_available_actions(_app: Application) {
    let task = manual().await;
    let row = tasks::find(task).await.unwrap();
    published(&row).await;
    let fake = fake("awake").await;
    Box::pin(feedback_round(&fake.host(), &row)).await;
    assert_eq!(gate_of(task).await, "post_publish_attention");

    tasks::update(task, &json!({"owner": Value::Null}))
        .await
        .unwrap();
    let shown = read_with_hub(&fake, task).await;
    assert!(
        !shown["hub"]["available_actions"]
            .as_array()
            .unwrap()
            .contains(&json!("step")),
        "{shown}"
    );
}

#[laravel::test(app = app)]
async fn recovered_failed_gate_wake_clears_attention_before_notifying_owner(_app: Application) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("asleep").await;
    let host = fake.host();
    set(
        "INSERT INTO instances (id, project_id, node, power) VALUES (?1, 1, (SELECT id FROM nodes WHERE name = 'dev'), 'asleep')",
        INSTANCE,
    )
    .await;
    let row = tasks::find(task).await.unwrap();
    published(&row).await;

    *fake.wake_error.lock().unwrap() = Some("The node is offline.".into());
    Box::pin(feedback_round(&host, &row)).await;
    woken(&fake).await;
    assert_eq!(
        tasks::find(task)
            .await
            .unwrap()
            .attention
            .as_ref()
            .map(|a| a.reason),
        Some(AttentionReason::WakeFailed)
    );
    assert_eq!(attention_told(&fake).await, 1);

    // Once the wake retries and succeeds, the wake-ready follow-up arrives with cleared attention.
    *fake.wake_error.lock().unwrap() = None;
    wake::retry(task).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert_eq!(attention_told(&fake).await, 2);
    let event = fake
        .deliveries
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|event| {
            event.event_kind == orbit_proto::conn::TaskEventKind::PostPublishAttention && event.wake
        })
        .cloned()
        .unwrap();
    assert!(!event.task.needs_attention, "{event:?}");
    assert_eq!(event.task.attention_reason, None, "{event:?}");
    assert!(
        event
            .task
            .summary
            .as_deref()
            .is_some_and(|s| s.contains("Its task instance is now awake and ready for task:step.")),
        "{event:?}"
    );
}

/// The history of the fake Conn: every thread's run `run-<n>` answered `Summary of run-<n>.`
fn answers_history(fake: &Fake) {
    *fake.history.lock().unwrap() = Some(Arc::new(|call| {
        let items = (1..=9)
            .flat_map(|n| {
                ["Working on it.".to_owned(), format!("Summary of run-{n}.")]
                    .into_iter()
                    .enumerate()
                    .map(move |(at, text)| {
                        serde_json::from_value(json!({
                            "itemId": format!("i{n}-{at}"), "runId": format!("run-{n}"), "type": "assistant_message",
                            "role": "assistant", "text": text, "attachmentCount": 0, "streaming": false,
                        }))
                        .unwrap()
                    })
            })
            .collect();
        Ok(orbit_proto::rpc::TaskHistoryReply {
            version: orbit_proto::conn::TASK_HISTORY_VERSION,
            thread_id: call.thread_id.clone(),
            delegated_from: None,
            status: orbit_proto::rpc::TaskHistoryStatus::Complete,
            reason: None,
            items,
            omitted_items: 0,
            oversized_items: vec![],
            export_next_cursor: None,
            export_has_more: false,
            children: vec![],
            children_next_cursor: None,
            children_has_more: false,
        })
    }));
}

/// The turns whose end the owner was told with its result: the run, its status and its summary.
fn results(events: &[orbit_proto::conn::TaskDelivery]) -> Vec<(String, String, String)> {
    events
        .iter()
        .filter_map(|event| {
            let ended = json!(event.task)["finishedAgent"].clone();
            let text = |field: &str| ended[field].as_str().unwrap_or_default().to_owned();
            (!ended.is_null()).then(|| {
                assert!(!event.wake, "Conn wakes the owner for it");
                (text("runId"), text("status"), text("summary"))
            })
        })
        .collect()
}

/// The owner's Conn Server is away from the review on, the reviewer approves while hosted CI runs, and the task parks at
/// once: nobody can read the sleeping task instance, so the Hub brings the results it read before the sleep.
#[laravel::test(app = app)]
async fn a_parked_turn_brings_its_result_to_an_owner_that_was_away(_app: Application) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    instance_row().await;
    let host = fake.host();
    answers_history(&fake);
    dispatch_with_host(&host, task).await.unwrap();
    crate::deliveries::settled().await;
    let accepted = std::mem::take(&mut *fake.deliveries.lock().unwrap());
    let implementer = accepted.last().unwrap().task.active_agent.clone().unwrap();

    fake.delivery_replies
        .lock()
        .unwrap()
        .extend(
            (0..40).map(|_| orbit_proto::rpc::TaskDeliverReply::Retryable {
                code: "conn.unavailable".into(),
                message: String::new(),
            }),
        );
    answer(task, &delivery_of(&sha(1))).await;
    check_passes(task).await;
    publish::schedule(fake.host(), task);
    published_now(&fake, task, &sha(1)).await;
    answer(task, &approval_of(&sha(1))).await;
    assert!(approved_draft_awaits_ci(task).await.unwrap());
    park::consider(&host, task).await.unwrap();
    super::park_tests::parked(&fake).await;
    park::settled().await;
    crate::deliveries::settled().await;
    fake.delivery_replies.lock().unwrap().clear();
    fake.deliveries.lock().unwrap().clear();

    let wakes_before = count(&fake, "instance_wake");
    crate::deliveries::returned(&["env-1".into()])
        .await
        .unwrap();
    crate::deliveries::settled().await;
    let events = std::mem::take(&mut *fake.deliveries.lock().unwrap());
    let reviewer = events
        .iter()
        .find_map(|event| event.task.active_agent.clone())
        .expect("the reviewer's turn is told first");
    assert_eq!(reviewer.role, "reviewer");
    let result = |run: &str| {
        (
            run.to_owned(),
            "completed".to_owned(),
            format!("Summary of {run}."),
        )
    };
    assert_eq!(
        results(&events),
        [result(&implementer.run_id), result(&reviewer.run_id)]
    );
    assert_eq!(fake.power(), "asleep", "nothing woke the task instance");
    assert_eq!(count(&fake, "instance_wake"), wakes_before);

    // Another look, and the next change, tell no result again.
    tasks::transaction(changed(task)).await.unwrap();
    crate::deliveries::returned(&["env-1".into()])
        .await
        .unwrap();
    crate::deliveries::settled().await;
    assert_eq!(results(&fake.deliveries.lock().unwrap()), []);
}

/// A run that failed for good parks the task. Its `turn_failed` is silent, so the result has to come along.
#[laravel::test(app = app)]
async fn a_parked_failed_turn_brings_its_failure(_app: Application) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    instance_row().await;
    let host = fake.host();
    dispatch_with_host(&host, task).await.unwrap();
    let failure = TurnFailure::only(TurnFailureReason::QuotaExhausted);
    assert!(
        failed_turn::end_run(task, &failure, None, Utc::now(), Utc::now())
            .await
            .unwrap()
    );
    crate::deliveries::settled().await;
    fake.deliveries.lock().unwrap().clear();
    // Conn answers no history: the reply is unknown, the end of the turn is not.
    assert!(park::consider(&host, task).await.unwrap());
    crate::deliveries::settled().await;
    let told = results(&fake.deliveries.lock().unwrap());
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].1, "failed");
    assert!(told[0].2.contains("quota_exhausted"), "{}", told[0].2);
}

fn away(fake: &Fake) {
    fake.delivery_replies
        .lock()
        .unwrap()
        .extend(
            (0..60).map(|_| orbit_proto::rpc::TaskDeliverReply::Retryable {
                code: "conn.unavailable".into(),
                message: String::new(),
            }),
        );
}

/// The events the owner gets once its Conn Server is back.
async fn back(fake: &Fake) -> Vec<Told> {
    crate::deliveries::settled().await;
    fake.delivery_replies.lock().unwrap().clear();
    fake.deliveries.lock().unwrap().clear();
    crate::deliveries::returned(&["env-1".into()])
        .await
        .unwrap();
    owner_events(fake).await
}

/// The owner's Conn Server is away from before the check passes until the draft is under review. Both of the Hub's
/// outcomes reach the owner, besides the turns, and nothing paused meanwhile.
#[laravel::test(app = app)]
async fn an_outage_over_check_and_publication_keeps_both_wakes(_app: Application) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    let fake = fake("awake").await;
    dispatch_with_host(&fake.host(), task).await.unwrap();
    owner_events(&fake).await;
    away(&fake);
    answer(task, &delivery_of(&sha(1))).await;
    check_passes(task).await;
    publish::schedule(fake.host(), task);
    published_now(&fake, task, &sha(1)).await;
    let events = back(&fake).await;
    let wakes: Vec<_> = events
        .iter()
        .filter(|event| event.1)
        .map(|event| event.0.as_str())
        .collect();
    assert_eq!(wakes, ["implement_finished", "pr_published"], "{events:?}");
    assert_eq!(gate_of(task).await, Value::Null);
    assert_eq!(tasks::find(task).await.unwrap().status, "reviewing");
    assert!(
        events
            .iter()
            .any(|event| event.2.as_ref().is_some_and(|turn| turn.0 == "reviewer"))
    );
}

/// One run of the agent's thread as the fake Conn tells it: its number, how it stands, the run its work began as, and the
/// last thing it said.
type ThreadRun = (u32, &'static str, u32, String);

/// How the work of the agent's thread stands.
#[derive(Clone, Copy, PartialEq)]
enum Work {
    Settled,
    Open,
    /// It goes on, on a Conn Server from before it told which run has the work of another.
    Untold,
}

/// What the fake Conn says of the agent's thread while it has `runs`, oldest first.
fn thread_runs(fake: &Fake, thread: &str, runs: &[ThreadRun], stands: Work) {
    let name = format!("run:{thread}:");
    let (known, all) = (runs.to_vec(), runs.to_vec());
    *fake.run_states.lock().unwrap() = Some(Arc::new(move |run| {
        let id = |n: u32| format!("{name}{n}");
        let active = known.iter().find(|(_, status, ..)| *status == "running");
        let asked = known.iter().find(|(n, ..)| id(*n) == run).unwrap();
        let mut state = json!({"runId": run, "status": asked.1});
        if stands != Work::Untold {
            let last = known
                .iter()
                .rfind(|(_, _, work, _)| *work == asked.2)
                .unwrap();
            state["work"] =
                json!({"firstRunId": id(asked.2), "lastRunId": id(last.0), "status": last.1});
        }
        ThreadActivity {
            status: active.or(known.last()).map(|run| run.1.to_owned()),
            active_run_id: active.map(|run| id(run.0)),
            latest_run_id: known.last().map(|run| id(run.0)),
            work_settled: Some(stands == Work::Settled),
            run: Some(serde_json::from_value(state).unwrap()),
            ..ThreadActivity::default()
        }
    }));
    let thread = thread.to_owned();
    *fake.history.lock().unwrap() = Some(Arc::new(move |call| {
        let items = if call.thread_id == thread {
            all.iter()
                .flat_map(|(n, _, _, said)| {
                    let run = format!("run:{thread}:{n}");
                    let asked = json!({
                        "itemId": format!("m{n}"), "runId": run, "type": "user_message",
                        "role": "user", "text": "Go on.", "attachmentCount": 0,
                    });
                    let told = json!({
                        "itemId": format!("i{n}"), "runId": run, "type": "assistant_message",
                        "role": "assistant", "text": said, "attachmentCount": 0, "streaming": false,
                    });
                    [Some(asked), (!said.is_empty()).then_some(told)]
                })
                .flatten()
                .map(|item| serde_json::from_value(item).unwrap())
                .collect()
        } else {
            vec![]
        };
        Ok(orbit_proto::rpc::TaskHistoryReply {
            version: orbit_proto::conn::TASK_HISTORY_VERSION,
            thread_id: call.thread_id.clone(),
            delegated_from: None,
            status: orbit_proto::rpc::TaskHistoryStatus::Complete,
            reason: None,
            items,
            omitted_items: 0,
            oversized_items: vec![],
            export_next_cursor: None,
            export_has_more: false,
            children: vec![],
            children_next_cursor: None,
            children_has_more: false,
        })
    }));
}

/// The agent's thread has runs up to `latest`, each sent by somebody, with `active` still at work.
fn runs_until(fake: &Fake, thread: &str, latest: u32, active: Option<u32>) {
    let runs: Vec<ThreadRun> = (1..=latest)
        .map(|n| match active {
            Some(active) if active == n => (n, "running", n, format!("Still at step {n}.")),
            _ => (n, "completed", n, format!("Run {n} is done.")),
        })
        .collect();
    let stands = if active.is_none() {
        Work::Settled
    } else {
        Work::Open
    };
    thread_runs(fake, thread, &runs, stands);
}

/// An owned manual task whose implementer handed in its work as the first run of its thread, which the check passed: it
/// waits at the gate `implement_finished`. Answers that turn.
async fn at_a_gate(fake: &Arc<Fake>) -> (i64, orbit_proto::conn::DeliveredAgent) {
    let task = manual().await;
    owned_by_a_thread(task).await;
    fake.conn_runs
        .store(true, std::sync::atomic::Ordering::SeqCst);
    instance_row().await;
    dispatch_with_host(&fake.host(), task).await.unwrap();
    crate::deliveries::settled().await;
    let turn = fake
        .deliveries
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .task
        .active_agent
        .clone()
        .unwrap();
    assert_eq!(turn.run_id, format!("run:{}:1", turn.thread_id));
    answer(task, &delivery_of(&sha(1))).await;
    assert!(
        run_check_as(task, task_checks::Kind::Verification)
            .await
            .is_none()
    );
    tasks::transaction(changed(task)).await.unwrap();
    assert_eq!(gate_of(task).await, "implement_finished");
    (task, turn)
}

/// Parks `task` at its gate. Answers the results this told its owner.
async fn park_at_gate(fake: &Arc<Fake>, task: i64) -> Vec<(String, String, String)> {
    owner_events(fake).await;
    park::asked(&fake.host(), task).await.unwrap();
    crate::deliveries::settled().await;
    results(&std::mem::take(&mut *fake.deliveries.lock().unwrap()))
}

async fn wake_at_gate(fake: &Arc<Fake>, task: i64) {
    fake.host().instance_wake(INSTANCE, vec![]).await.unwrap();
    gate::touch(task).await.unwrap();
}

/// The owner's message works in the second run of the agent's thread when the instance's Conn Server restarts: that run
/// ends `cancelled` and a later one goes on with its work. The gate parks meanwhile. What the cut run said is no result,
/// and neither is that it was cut. Once the work ended, the next park brings its last words, once, for the message's run.
#[laravel::test(app = app)]
async fn a_park_brings_no_result_of_a_run_that_goes_on_after_a_restart(_app: Application) {
    let fake = fake("awake").await;
    let (task, turn) = at_a_gate(&fake).await;
    let said = |text: &str| text.to_owned();
    let result = |n: u32, status: &str, text: &str| {
        (
            format!("run:{}:{n}", turn.thread_id),
            status.to_owned(),
            said(text),
        )
    };
    let first = (1, "completed", 1, said("Run 1 is done."));
    let cut = (2, "cancelled", 2, said("I looked at the menu."));
    // A message of the owner was queued behind it, and the restart holds the queue.
    let held = (3, "queued", 3, said(""));
    let goes_on = (4, "running", 2, said("Still at the menu."));
    let runs = [first.clone(), cut.clone(), held.clone(), goes_on];
    thread_runs(&fake, &turn.thread_id, &runs, Work::Open);
    assert_eq!(
        park_at_gate(&fake, task).await,
        [result(1, "completed", "Run 1 is done.")]
    );
    wake_at_gate(&fake, task).await;
    // A Conn Server that does not say whether another run goes on with a cut one: nothing is known of it.
    thread_runs(&fake, &turn.thread_id, &runs, Work::Untold);
    assert_eq!(park_at_gate(&fake, task).await, []);
    wake_at_gate(&fake, task).await;
    // It ended, and the message that waited works now: the later run was over before the earlier one.
    let over = (4, "completed", 2, said("The menu works now."));
    let held = (3, "running", 3, said("Now the other thing."));
    let runs = [first.clone(), cut.clone(), held, over.clone()];
    thread_runs(&fake, &turn.thread_id, &runs, Work::Open);
    assert_eq!(
        park_at_gate(&fake, task).await,
        [result(2, "completed", "The menu works now.")]
    );
    wake_at_gate(&fake, task).await;
    let held = (3, "completed", 3, said("The other thing works."));
    thread_runs(
        &fake,
        &turn.thread_id,
        &[first, cut, held, over],
        Work::Settled,
    );
    assert_eq!(
        park_at_gate(&fake, task).await,
        [result(3, "completed", "The other thing works.")]
    );
    wake_at_gate(&fake, task).await;
    assert_eq!(park_at_gate(&fake, task).await, [], "each once");
}

/// The owner's message ended its run and left work in the background, whose end starts a run of its own. The first run's
/// words are no last word while that work goes on. A run that was stopped for good is told as stopped, and one that failed
/// without a word as failed.
#[laravel::test(app = app)]
async fn a_park_brings_the_last_word_of_an_owners_run_once_its_work_settled(_app: Application) {
    let fake = fake("awake").await;
    let (task, turn) = at_a_gate(&fake).await;
    let run = |n: u32| format!("run:{}:{n}", turn.thread_id);
    let first = (1, "completed", 1, "Run 1 is done.".to_owned());
    let waits = (2, "completed", 2, "I wait for the build.".to_owned());
    thread_runs(
        &fake,
        &turn.thread_id,
        &[first.clone(), waits.clone()],
        Work::Open,
    );
    let told = park_at_gate(&fake, task).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0, run(1));
    wake_at_gate(&fake, task).await;
    let built = (3, "completed", 2, "The build is green.".to_owned());
    let stopped = (4, "interrupted", 4, "I began.".to_owned());
    let silent = (5, "failed", 5, String::new());
    let runs = [first, waits, built, stopped, silent];
    thread_runs(&fake, &turn.thread_id, &runs, Work::Settled);
    let told = park_at_gate(&fake, task).await;
    assert_eq!(told.len(), 3, "{told:?}");
    let failed = "The agent's run failed.".to_owned();
    assert_eq!(told[2], (run(5), "failed".to_owned(), failed));
    let green = "The build is green.".to_owned();
    assert_eq!(told[0], (run(2), "completed".to_owned(), green));
    assert_eq!((&told[1].0, told[1].1.as_str()), (&run(4), "interrupted"));
    assert!(told[1].2.contains("I began."), "{told:?}");
}

/// A restart cut the turn the Hub started, and the run that went on with it gave the last reply. That reply is the turn's.
#[laravel::test(app = app)]
async fn a_turn_that_a_restart_cut_is_told_with_the_reply_of_the_run_that_went_on(
    _app: Application,
) {
    let fake = fake("awake").await;
    let (task, turn) = at_a_gate(&fake).await;
    let cut = (1, "cancelled", 1, "I looked at the menu.".to_owned());
    let over = (2, "completed", 1, "The menu works now.".to_owned());
    thread_runs(&fake, &turn.thread_id, &[cut, over], Work::Settled);
    let told = park_at_gate(&fake, task).await;
    let reply = "The menu works now.".to_owned();
    assert_eq!(told, [(turn.run_id.clone(), "completed".to_owned(), reply)]);
}

/// The owner sends the implementer a message of its own while the task waits at a gate, and the gate parks. A run that is
/// still at work froze with the instance: what it said so far is no result. Once Conn confirms its end, the next park
/// brings its real last reply, once, and a run that had ended is never lost.
#[laravel::test(app = app)]
async fn a_park_brings_the_result_of_an_owners_run_only_after_its_confirmed_end(_app: Application) {
    let fake = fake("awake").await;
    let (task, turn) = at_a_gate(&fake).await;
    let park = async || park_at_gate(&fake, task).await;
    let wake = async || wake_at_gate(&fake, task).await;
    let result = |n: u32| {
        (
            format!("run:{}:{n}", turn.thread_id),
            "completed".to_owned(),
            format!("Run {n} is done."),
        )
    };
    // The second run had ended, the third is at work.
    runs_until(&fake, &turn.thread_id, 3, Some(3));
    assert_eq!(park().await, [result(1), result(2)]);
    wake().await;
    // Conn does not answer about the thread: nothing more is confirmed.
    *fake.run_states.lock().unwrap() = None;
    assert_eq!(park().await, []);
    wake().await;
    runs_until(&fake, &turn.thread_id, 3, None);
    assert_eq!(park().await, [result(3)]);
    wake().await;
    assert_eq!(park().await, [], "each result once");
}
