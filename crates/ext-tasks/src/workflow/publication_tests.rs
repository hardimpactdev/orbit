//! A committed task publication sends one publication hint for its head (`ci.actions_observe`, chart
//! `docs/flows/ci/actions-observe.mmd`): from automatic scheduling and from `task:complete`, never from a publication
//! that rolled back or failed, and without changing the publication's outcome. The steps run against the wake tests'
//! fake Host.

use std::sync::atomic::{AtomicBool, Ordering};

use orbit_extension::task_publication::{TaskPublicationHook, TaskPublished};

use super::*;

const NEWER: &str = "89abcdef0123456789abcdef0123456789abcdef";

/// The Hub's publication hook as the test sees it: every hint, in order. While `failing`, the work each hint
/// starts in the background fails or never ends, as a broken or stalled observer would.
#[derive(Default)]
struct Hints {
    sent: Mutex<Vec<TaskPublished>>,
    failing: AtomicBool,
}

impl TaskPublicationHook for Hints {
    fn published(&self, publication: TaskPublished) {
        self.sent.lock().unwrap().push(publication);
        if self.failing.load(Ordering::SeqCst) {
            laravel::task::spawn(async {
                Err::<(), _>(Refusal::conflict("github.forbidden", "x"))
            });
            laravel::task::spawn(std::future::pending::<()>());
        }
    }
}

/// The wake tests' app with [`Hints`] bound as the publication hook and the Fake opening transactions.
fn hooked() -> Application {
    crate::tests::app_with(|services| {
        services.singleton(|_| async { Ok(Fake::default()) });
        services.singleton_as(|app| async move {
            let fake: Arc<Fake> = app.resolve::<Fake>().await?;
            let host: Arc<dyn Host> = fake;
            Ok(host)
        });
        services.singleton_as(|app| async move {
            let fake: Arc<Fake> = app.resolve::<Fake>().await?;
            let transactions: Arc<dyn Transactions> = fake;
            Ok(transactions)
        });
        services.singleton(|_| async { Ok(MergeQueue::default()) });
        services.singleton_as(|app| async move {
            let queue: Arc<MergeQueue> = app.resolve::<MergeQueue>().await?;
            let queue: Arc<dyn TaskMergeQueue> = queue;
            Ok(queue)
        });
        services.singleton(|_| async { Ok(Hints::default()) });
        services.singleton_as(|app| async move {
            let hints: Arc<Hints> = app.resolve::<Hints>().await?;
            let hook: Arc<dyn TaskPublicationHook> = hints;
            Ok(hook)
        });
    })
}

async fn hints() -> Arc<Hints> {
    laravel::container::resolve::<Hints>().await.unwrap().into()
}

async fn merge_queue() -> Arc<MergeQueue> {
    laravel::container::resolve::<MergeQueue>()
        .await
        .unwrap()
        .into()
}

fn hint(task: i64, head: &str) -> TaskPublished {
    TaskPublished {
        task,
        repository_id: REPOSITORY_ID,
        pull_request: 7,
        head: commit(head),
    }
}

/// `group`'s reviewer approved `head` in its agent run `run`, and it is not published yet.
async fn approve(group: &Row, head: &str, run: &str) {
    let mut workflow = queue(group, Role::Reviewer, Some(commit(head)), "Review.")
        .await
        .unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the reviewer")
    };
    let review: Review = serde_json::from_value(json!({
        "verdict": "approved",
        "commit": head,
        "blocking_findings": [], "objective_evidence":[{"id":"test","evidence":"Reviewed checkout"}],
        "title": "Fix checkout",
        "body": "Describe what changed.",
    }))
    .unwrap();
    store::handoff(group.id, group.id, active.id, run, Receipt::Review(&review))
        .await
        .unwrap();
    workflow.step = Step::Approved(commit(head));
    store::save(group.id, &workflow).await.unwrap();
    store::progress(group.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
}

/// Publishes `task` as automatic scheduling does and waits until its background work has ended.
async fn schedule(fake: &Arc<Fake>, task: i64) {
    let before = fake.calls().len();
    publish::schedule(fake.host(), task);
    for _ in 0..400 {
        let calls = fake.calls();
        let tail = &calls[before..];
        // The schedule ends with a park after a publication, or right after a publication that failed.
        if tail.contains(&"instance_sleep_frozen")
            || (tail.contains(&"ready_task_pull_request")
                && fake.publish_refusal.lock().unwrap().is_some())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Let the publication's last transaction and the hint after it run.
    tokio::time::sleep(Duration::from_millis(50)).await;
    woken(fake).await;
}

/// What a publication leaves behind: the Host steps, the task's status and attention, the recorded pull request and
/// the tasks the merge queue was told about.
#[derive(Debug, PartialEq)]
struct Outcome {
    calls: Vec<&'static str>,
    status: TaskStatus,
    attention: Option<AttentionReason>,
    pull_request: Option<(u64, String)>,
    merge_queue: Vec<i64>,
}

async fn outcome(fake: &Fake, task: i64) -> Outcome {
    let row = tasks::find(task).await.unwrap();
    Outcome {
        calls: fake.calls(),
        status: tasks::status_of(&row).unwrap(),
        attention: attention(&row),
        pull_request: publish::pull_request(task)
            .await
            .unwrap()
            .map(|pr| (pr.number, pr.commit.as_str().to_owned())),
        merge_queue: merge_queue().await.published.lock().unwrap().clone(),
    }
}

/// The outcome of publishing `HEAD` by automatic scheduling, with or without a hook bound.
fn published_outcome(task: i64) -> Outcome {
    Outcome {
        calls: vec![
            "export_task_branch",
            "push_task_branch",
            "ready_task_pull_request",
            "instance_sleep_frozen",
        ],
        status: TaskStatus::WaitingForReview,
        attention: None,
        pull_request: Some((7, HEAD.to_owned())),
        merge_queue: vec![task],
    }
}

#[laravel::test(app = hooked)]
async fn automatic_publication_requests_one_refresh_for_the_published_head(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    let fake = fake("awake").await;

    schedule(&fake, group.id).await;

    assert_eq!(*hints().await.sent.lock().unwrap(), [hint(group.id, HEAD)]);
    assert_eq!(outcome(&fake, group.id).await, published_outcome(group.id));
}

/// `task:complete` never publishes: an approved task with no merged pull request is refused with `tasks.not_merged`
/// before anything starts, also with `force`, and keeps its Instance and its approval unpublished.
#[laravel::test(app = hooked)]
async fn task_complete_without_a_merged_pull_request_publishes_nothing(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    let fake = fake("awake").await;

    for body in [&b""[..], br#"{"force": true}"#] {
        let refused = lifecycle::end(
            fake.host(),
            group.id,
            lifecycle::End::Complete,
            crate::teardown::EndInput::parse(body).unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!((refused.status, refused.code), (409, "tasks.not_merged"));
    }

    assert!(hints().await.sent.lock().unwrap().is_empty());
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(
        tasks::status_of(&task).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert!(task.merged_at.is_none());
    assert!(publish::pull_request(group.id).await.unwrap().is_none());
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(fake.operation_inputs().len(), 0);
}

#[laravel::test(app = hooked)]
async fn a_rolled_back_publication_requests_no_refresh(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    let fake = fake("awake").await;
    *fake.rollback_publication.lock().unwrap() = true;

    let refused = publish::release(&fake.host(), group.id).await.unwrap_err();
    assert_eq!(refused.code, "internal", "{refused:?}");

    assert!(hints().await.sent.lock().unwrap().is_empty());
    assert!(publish::pull_request(group.id).await.unwrap().is_none());
    // The pull request reached GitHub, but nothing counts as published.
    assert_eq!(
        fake.calls(),
        [
            "export_task_branch",
            "push_task_branch",
            "ready_task_pull_request"
        ]
    );
}

#[laravel::test(app = hooked)]
async fn a_failed_publication_requests_no_refresh(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    let fake = fake("awake").await;
    *fake.publish_refusal.lock().unwrap() = Some(Refusal::conflict(
        "tasks.pull_request_unowned",
        "The pull request is outside the task's GitHub App publication.",
    ));

    schedule(&fake, group.id).await;

    assert!(hints().await.sent.lock().unwrap().is_empty());
    assert!(publish::pull_request(group.id).await.unwrap().is_none());
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::PublishFailed));
}

#[laravel::test(app = hooked)]
async fn an_observer_failure_leaves_the_publication_successful(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    let fake = fake("awake").await;
    hints().await.failing.store(true, Ordering::SeqCst);

    tokio::time::timeout(
        Duration::from_secs(5),
        publish::release(&fake.host(), group.id),
    )
    .await
    .expect("the publication does not wait for the observer")
    .unwrap();

    assert_eq!(*hints().await.sent.lock().unwrap(), [hint(group.id, HEAD)]);
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), None);
    assert_eq!(
        tasks::status_of(&task).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert!(
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
}

#[laravel::test(app = hooked)]
async fn an_approved_workflow_without_an_independent_receipt_cannot_publish(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    tasks_store::sql("UPDATE task_agents SET role = 'implementer' WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    let fake = fake("awake").await;
    let refused = publish::release(&fake.host(), group.id).await.unwrap_err();
    assert_eq!(refused.code, "tasks.approval_unavailable");
    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert!(publish::pull_request(group.id).await.unwrap().is_none());
}

#[laravel::test(app = hooked)]
async fn a_republication_with_a_newer_head_requests_the_new_head(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    let fake = fake("awake").await;
    publish::release(&fake.host(), group.id).await.unwrap();

    // The old head is still held by a CI eviction. A reviewed fix must reach GitHub before
    // hosted checks can report anything for its head.
    tasks_store::sql(
        "INSERT INTO task_pull_state (project_id, pull_request, dequeued_sha, dequeued_reason)
         VALUES (?1, 7, ?2, 'CI_FAILURE')",
    )
    .unwrap()
    .bind(group.project_id)
    .bind(HEAD)
    .statement()
    .await
    .unwrap();
    approve(&group, NEWER, "run-2").await;
    publish::release(&fake.host(), group.id).await.unwrap();

    assert_eq!(
        *hints().await.sent.lock().unwrap(),
        [hint(group.id, HEAD), hint(group.id, NEWER)]
    );
    // The newer publication replaces the task's pull request record, as before.
    let stored = publish::pull_request(group.id).await.unwrap().unwrap();
    assert_eq!((stored.number, stored.commit), (7, commit(NEWER)));
}

#[laravel::test(app = hooked)]
async fn task_status_and_merge_behaviour_with_the_hook_bound(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    let fake = fake("awake").await;
    schedule(&fake, group.id).await;
    assert_eq!(outcome(&fake, group.id).await, published_outcome(group.id));
}

/// The same publication without a hook bound, as before publication hints: the outcome is identical.
#[laravel::test(app = app)]
async fn task_status_and_merge_behaviour_without_a_hook(_app: Application) {
    let group = task_with_instance().await;
    approve(&group, HEAD, "run-1").await;
    let fake = fake("awake").await;
    schedule(&fake, group.id).await;
    assert_eq!(outcome(&fake, group.id).await, published_outcome(group.id));
}

#[laravel::test(app = hooked)]
async fn local_check_exports_and_pushes_before_the_fresh_reviewer(_app: Application) {
    let group = task_with_instance().await;
    let task = group.id;
    let first = queue(&group, Role::Implementer, None, "Implement")
        .await
        .unwrap();
    store::save(task, &first).await.unwrap();
    let head = commit(HEAD);
    crate::workflow::review_guard_tests::deliver(task, "delivery", &head).await;
    assert!(
        crate::workflow::review_guard_tests::run_check(task)
            .await
            .is_none()
    );
    let fake = fake("awake").await;
    dispatch_with_host(&fake.host(), task).await.unwrap();
    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert!(publication(task).await.unwrap().unwrap().draft);
    publish::release(&fake.host(), task).await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            "export_task_branch",
            "push_task_branch",
            "ready_task_pull_request",
            "task_turn"
        ]
    );
    assert!(publish::already_published(task, &head).await.unwrap());
    assert!(approved_review(task).await.unwrap().is_none());
    publish::release(&fake.host(), task).await.unwrap();
    assert_eq!(fake.calls().len(), 4);
}

#[laravel::test(app = hooked)]
async fn failed_project_or_objective_check_never_exports_or_starts_review(_app: Application) {
    let mut group = task_with_instance().await;
    let task = group.id;
    let objective = &mut group.objectives.as_mut().unwrap()[0];
    objective.verify_command = Some("test -f cart".into());
    objective.directory = Some(".".into());
    tasks_store::save(&group, Utc::now()).await.unwrap();
    let first = queue(&group, Role::Implementer, None, "Implement")
        .await
        .unwrap();
    store::save(task, &first).await.unwrap();
    let fake = fake("awake").await;
    for (run, sha, results) in [
        ("project", HEAD, json!([])),
        (
            "objective",
            NEWER,
            json!([{"id":"test","status":"failed","exit_code":1,"output":"checked","seconds":0.1}]),
        ),
    ] {
        let head = commit(sha);
        crate::workflow::review_guard_tests::deliver(task, run, &head).await;
        let pending = pending_check(task).await.unwrap().unwrap();
        let checked = serde_json::from_value(json!({
            "exit_code":1, "project_exit_code": (run == "objective").then_some(0), "output":"checked",
            "objective_results":results
        })).unwrap();
        let (failure, _) = tasks::transaction(settle_and_record(
            task,
            pending.handoff_id,
            head,
            task_checks::Run {
                kind: task_checks::Kind::Command,
                project: true,
                refusal: None,
            },
            Ok(checked),
        ))
        .await
        .unwrap();
        assert!(failure.is_some());
        assert!(!should_publish(task).await.unwrap());
        publish::release(&fake.host(), task).await.unwrap();
        assert_eq!(fake.calls(), Vec::<&str>::new());
        assert!(publish::pull_request(task).await.unwrap().is_none());
        assert!(
            crate::workflow::review_guard_tests::implementer_prompt(task)
                .await
                .contains("Fix the failure")
        );
    }
}

async fn conflict_round(task: i64) -> Workflow {
    let round = MergeRound {
        head: commit(HEAD),
        base: commit(BASE),
        base_branch: "main".into(),
    };
    tasks::transaction(begin_merge_round(
        task,
        store::agent_for(task, Role::Implementer).await.unwrap(),
        round.clone(),
        Uuid::now_v7(),
        &crate::conflict::instruction(&round),
        crate::conflict::Source::Request,
    ))
    .await
    .unwrap();
    store::workflow(task).await.unwrap().unwrap()
}

#[laravel::test(app = app)]
async fn manual_green_rerun_respects_a_redraft_and_keeps_a_ready_pull_ready(_app: Application) {
    let task = gate_tests::manual().await;
    let group = tasks::find(task).await.unwrap();
    let fake = fake("awake").await;
    approve(&group, HEAD, "review").await;
    published(&group).await;
    let head = commit(HEAD);
    let red = GitHubFeedback {
        source: FeedbackSource::Checks(head.clone()),
        ..feedback()
    };
    assert_eq!(
        record_feedback(task, red).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    let recovery = red_ci_recovery(task).await.unwrap().unwrap();
    assert!(recovery.recoverable && !recovery.allows_draft);
    assert!(
        !tasks::transaction(recover_green_rerun(task, &head, PullDraftState::Draft))
            .await
            .unwrap()
    );
    assert!(gate::paused(task).await.unwrap());
    assert!(
        tasks::transaction(recover_green_rerun(task, &head, PullDraftState::Ready))
            .await
            .unwrap()
    );
    let saved = store::workflow(task).await.unwrap().unwrap();
    assert!(matches!(saved.step, Step::Approved(commit) if commit == head));
    assert!(saved.gate.is_none());
    assert!(
        saved
            .review
            .draft
            .as_ref()
            .is_some_and(|draft| draft.head == head && draft.ready)
    );
    assert!(tasks::find(task).await.unwrap().attention.is_none());

    let next = conflict_round(task).await;
    assert!(next.review.draft.is_none() && next.review.restore == Some(head.clone()));
    dispatch_with_host(&fake.host(), task).await.unwrap();
    assert!(turn_accepted(
        &store::workflow(task).await.unwrap().unwrap()
    ));
    assert_eq!(*merge_queue().await.restores.lock().unwrap(), [head]);
}

#[laravel::test(app = app)]
async fn interactive_repairs_discard_stale_managed_draft_markers(_app: Application) {
    let task = gate_tests::manual().await;
    let group = tasks::find(task).await.unwrap();
    let fake = fake("awake").await;
    published(&group).await;
    let mut stale = store::workflow(task).await.unwrap().unwrap();
    stale.interactive = Some(InteractiveWorkflow {
        turns: 1,
        finished_commit: Some(commit(HEAD)),
        ..InteractiveWorkflow::default()
    });
    stale.review.draft = Some(Draft {
        head: commit(HEAD),
        needs_evidence: false,
        ci: Some(CiOutcome::Green),
        reviewed: true,
        rejection: None,
        ready: true,
        update_body: false,
    });
    store::save(task, &stale).await.unwrap();
    let repair = feedback::Repair {
        source: feedback().source.key(),
        brief: feedback().body,
    };
    queue_fixup(&group, commit(HEAD), repair, &mut stale)
        .await
        .unwrap();
    assert!(stale.review.draft.is_none() && stale.review.restore.is_none());

    let next = conflict_round(task).await;
    assert!(next.review.draft.is_none() && next.review.restore.is_none());
    let mut pending = next;
    pending.review.restore = Some(commit(HEAD));
    store::save(task, &pending).await.unwrap();
    dispatch_with_host(&fake.host(), task).await.unwrap();
    let sent = store::workflow(task).await.unwrap().unwrap();
    assert!(turn_accepted(&sent) && sent.review.restore.is_none());
    assert!(merge_queue().await.restores.lock().unwrap().is_empty());
}

#[laravel::test(app = app)]
async fn interactive_persisted_unready_draft_is_discarded_before_reconciliation(_app: Application) {
    let task = gate_tests::manual().await;
    let group = tasks::find(task).await.unwrap();
    let head = commit(HEAD);
    approve(&group, HEAD, "review").await;
    published(&group).await;
    let mut wf = store::workflow(task).await.unwrap().unwrap();
    wf.interactive = Some(InteractiveWorkflow {
        turns: 1,
        finished_commit: Some(head.clone()),
        ..InteractiveWorkflow::default()
    });
    store::save(task, &wf).await.unwrap();

    let stale_draft = serde_json::to_string(&Draft {
        head: head.clone(),
        needs_evidence: false,
        ci: Some(CiOutcome::Green),
        reviewed: true,
        rejection: None,
        ready: false,
        update_body: false,
    })
    .unwrap();
    tasks_store::sql(
        "UPDATE task_workflows
         SET state = json_set(state, '$.review.draft', json(?2), '$.review.restore', ?3)
         WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(stale_draft)
    .bind(HEAD)
    .statement()
    .await
    .unwrap();

    assert!(draft(task).await.unwrap().is_none());
    assert!(ready(task, &head).await.is_err());
    assert!(!tasks::transaction(join(task, &head, None)).await.unwrap());
    assert!(!approved_draft_awaits_ci(task).await.unwrap());
    let loaded = store::workflows(&[task]).await.unwrap();
    assert_eq!(loaded.len(), 1);
    assert!(loaded[0].1.review.draft.is_none() && loaded[0].1.review.restore.is_none());

    let red = GitHubFeedback {
        source: FeedbackSource::Checks(head.clone()),
        ..feedback()
    };
    assert_eq!(
        record_feedback(task, red).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    let recovery = red_ci_recovery(task).await.unwrap().unwrap();
    assert!(recovery.recoverable && !recovery.allows_draft);
    assert!(
        !tasks::transaction(recover_green_rerun(task, &head, PullDraftState::Draft))
            .await
            .unwrap()
    );
    assert!(
        tasks::transaction(recover_green_rerun(task, &head, PullDraftState::Ready))
            .await
            .unwrap()
    );
    assert!(draft(task).await.unwrap().is_none());
}

#[laravel::test(app = hooked)]
async fn restore_failure_retries_before_relay_and_success_consumes_the_marker(_app: Application) {
    use crate::retries::{self, RetryKind};
    let group = task_with_instance().await;
    published(&group).await;
    let task = group.id;
    let fake = fake("awake").await;
    let host = fake.host();
    let queue_service = merge_queue().await;
    *queue_service.restore_error.lock().unwrap() =
        Some(Refusal::new(503, "github.unavailable", "Transient failure"));
    let mut next = queue(&group, Role::Implementer, None, "Correct the delivery")
        .await
        .unwrap();
    next.review.restore = Some(commit(HEAD));
    store::save(task, &next).await.unwrap();
    dispatch_with_host(&host, task).await.unwrap();
    assert_eq!(
        attention(&tasks::find(task).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
    assert!(
        retries::get(task, RetryKind::TurnDispatch)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(fake.calls(), Vec::<&str>::new());
    assert_eq!(
        store::workflow(task).await.unwrap().unwrap().review.restore,
        Some(commit(HEAD))
    );

    // Restoration succeeds, then Conn is unavailable. The next retry only resends the turn.
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.timeout", "Lost reply."));
    retries::tick_at(&host, Utc::now() + chrono::TimeDelta::hours(1))
        .await
        .unwrap();
    assert!(
        store::workflow(task)
            .await
            .unwrap()
            .unwrap()
            .review
            .restore
            .is_none()
    );
    *fake.turn_refusal.lock().unwrap() = None;
    retries::tick_at(&host, Utc::now() + chrono::TimeDelta::hours(2))
        .await
        .unwrap();
    assert_eq!(fake.calls(), ["task_turn", "task_turn"]);
    assert_eq!(
        *queue_service.restores.lock().unwrap(),
        [commit(HEAD), commit(HEAD)]
    );
    assert!(turn_accepted(
        &store::workflow(task).await.unwrap().unwrap()
    ));
}

#[laravel::test(app = hooked)]
async fn merged_round_continues_local_repairs_without_restoring_the_closed_pull(_app: Application) {
    let group = task_with_instance().await;
    let task = group.id;
    published(&group).await;
    tasks_store::sql("UPDATE tasks SET merged_at=?2 WHERE id=?1")
        .unwrap()
        .bind(task)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    let fake = fake("awake").await;
    let mut work = queue(&group, Role::Implementer, None, "Continue")
        .await
        .unwrap();
    work.review.restore = Some(commit(HEAD));
    store::save(task, &work).await.unwrap();
    dispatch_with_host(&fake.host(), task).await.unwrap();
    let mut saved = store::workflow(task).await.unwrap().unwrap();
    assert!(saved.review.restore.is_none());
    queue_repair(&group, &mut saved, "Fix the local check".into())
        .await
        .unwrap();
    store::save(task, &saved).await.unwrap();
    dispatch_with_host(&fake.host(), task).await.unwrap();
    assert_eq!(fake.calls(), ["task_turn", "task_turn"]);
    assert_eq!(
        *merge_queue().await.restores.lock().unwrap(),
        Vec::<Commit>::new()
    );
}

#[laravel::test(app = hooked)]
async fn conflict_draft_reviewer_and_repair_retry_their_own_pending_turn(_app: Application) {
    use crate::retries::{self, RetryKind};
    let group = task_with_instance().await;
    let task = group.id;
    published(&group).await;
    let fake = fake("awake").await;
    let host = fake.host();
    for role in [Role::Reviewer, Role::Implementer] {
        let candidate = (role == Role::Reviewer).then(|| commit(HEAD));
        let mut next = queue(&group, role, candidate, "Continue the conflict round")
            .await
            .unwrap();
        next.merge_round = Some(MergeRound {
            head: commit(BASE),
            base: commit(NEWER),
            base_branch: "main".into(),
        });
        if role == Role::Reviewer {
            next.review.draft = Some(Draft {
                head: commit(HEAD),
                ready: false,
                needs_evidence: false,
                ci: None,
                reviewed: false,
                rejection: None,
                update_body: false,
            });
        } else {
            next.review.rejected = Some(commit(HEAD));
        }
        store::save(task, &next).await.unwrap();
        assert!(dispatch_pending(task).await.unwrap());
        *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.timeout", "Lost reply."));
        dispatch_with_host(&host, task).await.unwrap();
        assert_eq!(
            attention(&tasks::find(task).await.unwrap()),
            Some(AttentionReason::TurnFailed)
        );
        assert!(
            conflict_view(task)
                .await
                .unwrap()
                .unwrap()
                .unacknowledged
                .is_none()
        );
        assert!(
            retries::get(task, RetryKind::TurnDispatch)
                .await
                .unwrap()
                .is_some()
        );
        *fake.turn_refusal.lock().unwrap() = None;
        retries::tick_at(&host, Utc::now() + chrono::TimeDelta::hours(1))
            .await
            .unwrap();
        assert!(turn_accepted(
            &store::workflow(task).await.unwrap().unwrap()
        ));
        assert!(attention(&tasks::find(task).await.unwrap()).is_none());
    }
    assert_eq!(fake.calls(), ["task_turn"; 4]);
}
