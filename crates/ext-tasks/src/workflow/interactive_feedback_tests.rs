//! Revisions of an interactive task after `task:finish`, against the wake tests' fake Host. An interactive task never
//! has subtasks: `task:request-changes`, late annotation corrections, trusted GitHub feedback and red CI each run a
//! round on the task itself, recorded in `task_feedback_fixups` with no subtask and completed by its approval, which
//! publishes to the same pull request. While the task is still edited, none of them act. A late annotation batch held
//! mid-Finish waits through a rejection and goes once the pull request opens. A Linux interactive task's end removes
//! its copy, gives its annotator reservation back and ends its preview, unless unsaved work holds the end.

use orbit_extension::task_pull_requests::TaskPullRequests as _;

use super::*;
use crate::annotation::{self, Arrival, Route, Stage};
use crate::{correction, reservation};

const NEW: &str = "1111111111111111111111111111111111111111";
const NEWER: &str = "2222222222222222222222222222222222222222";
const NOTE: &str = "PROOF-ANNOTATION-B: the header overlaps the logo.";

/// The open pull request 7 on `head`, as GitHub answers it.
async fn live(head: &str) {
    let queue = laravel::container::resolve::<MergeQueue>().await.unwrap();
    *queue.live.lock().unwrap() = Some(orbit_extension::task_merge::LivePullRequest {
        number: 7,
        head: commit(head),
        head_branch: NAME.into(),
        base: commit(BASE),
        base_branch: "main".into(),
        base_tip: commit(BASE),
        open: true,
        draft: false,
        mergeable: Some(true),
        queued: false,
    });
}

async fn publication(task: i64, head: &str) {
    tasks_store::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (task_id) DO UPDATE SET pull_request = excluded.pull_request",
    )
    .unwrap()
    .bind(task)
    .bind(
        json!({"number": 7, "url": "https://github.com/acme/shop/pull/7", "commit": head})
            .to_string(),
    )
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    live(head).await;
}

fn finished(turns: u32) -> InteractiveWorkflow {
    InteractiveWorkflow {
        turns,
        last_request: None,
        last_run_id: None,
        finished_commit: Some(commit(HEAD)),
        recovered_request_id: None,
    }
}

/// An interactive Linux task the user finished: its candidate `HEAD` was checked, approved and published on pull
/// request 7, and it waits for review.
async fn interactive_published() -> Row {
    let group = interactive_started().await;
    super::park_tests::approved(&group).await;
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.interactive = Some(finished(1));
    workflow.review_approval_id = Some("approval-1".into());
    store::save(group.id, &workflow).await.unwrap();
    publication(group.id, HEAD).await;
    tasks::find(group.id).await.unwrap()
}

fn review(verdict: &str, head: &str) -> Review {
    let receipt = if verdict == "approved" {
        json!({
            "verdict": verdict,
            "commit": head,
            "blocking_findings": [], "objective_evidence":[{"id":"test","evidence":"Reviewed checkout"}],
            "title": "Edit the page",
            "body": "Describe what changed.",
        })
    } else {
        json!({
            "verdict": verdict,
            "commit": head,
            "blocking_findings": [{"category": "regression", "description": "The header still overlaps."}],
        })
    };
    serde_json::from_value(receipt).unwrap()
}

/// The round's reviewer returns `verdict` on `head`, with its receipt, as an observed review turn applies it.
async fn reviewed(task: i64, verdict: &str, head: &str) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let reviewer = store::agent_for(task, Role::Reviewer).await.unwrap();
    let receipt = review(verdict, head);
    let run = format!("run-{verdict}-{head}");
    store::handoff(task, task, reviewer, &run, Receipt::Review(&receipt))
        .await
        .unwrap();
    apply_review(task, &mut workflow, review(verdict, head), None)
        .await
        .unwrap();
    store::save(task, &workflow).await.unwrap();
}

/// Settles every Operation the fake Host still runs.
async fn settle(fake: &Fake) {
    for _ in 0..400 {
        let running: Vec<Uuid> = fake
            .operations
            .lock()
            .unwrap()
            .iter()
            .filter(|run| run.job.is_some())
            .map(|run| run.facts.id)
            .collect();
        if running.is_empty() {
            return;
        }
        for id in running {
            fake.settle(id).await;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Each `task_feedback_fixups` row of `task`: its source, whether it names a subtask, and whether it is completed.
async fn fixups(task: i64) -> Vec<(String, bool, bool)> {
    tasks_store::sql(
        "SELECT source, subtask_id IS NOT NULL, completed_at IS NOT NULL FROM task_feedback_fixups
         WHERE task_id = ?1 ORDER BY rowid",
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
        )
    })
    .collect()
}

/// Each correction round of `task`: its candidate and whether its approval was recorded.
async fn corrections(task: i64) -> Vec<(Option<String>, bool)> {
    tasks_store::sql(
        "SELECT candidate_commit, approved_at IS NOT NULL FROM task_corrections WHERE task_id = ?1 ORDER BY round",
    )
    .unwrap()
    .bind(task)
    .select()
    .await
    .unwrap()
    .iter()
    .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
    .collect()
}

async fn no_subtasks(task: i64) {
    assert!(tasks_store::subtasks(task).await.unwrap().is_empty());
}

fn turns(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|call| **call == "task_turn")
        .count()
}

/// The round runs on the task itself after `base`, for `source`, still delivered as a finished interactive task.
async fn top_level_round(task: i64, source: &str, base: &str) -> Workflow {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected an active agent")
    };
    assert_eq!(store::agent(active.id).await.unwrap().scope_id, task);
    assert_eq!(workflow.feedback_source.as_deref(), Some(source));
    assert_eq!(workflow.feedback_base, Some(commit(base)));
    assert_eq!(
        workflow
            .interactive
            .as_ref()
            .and_then(|state| state.finished_commit.clone()),
        Some(commit(HEAD))
    );
    assert!(active.candidate.is_none());
    workflow
}

/// Publishes the approval as automatic scheduling does and waits until pull request 7 carries `head` and the task,
/// which then only waits, has parked. The next round's turn goes out at the end of a wake ([`woken`]).
async fn republished(fake: &Arc<Fake>, task: i64, head: &str) {
    live(head).await;
    publish::schedule(fake.host(), task);
    for _ in 0..400 {
        if publish::pull_request(task)
            .await
            .unwrap()
            .is_some_and(|pull| pull.commit == commit(head))
            && fake.power() == "asleep"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let pull = publish::pull_request(task).await.unwrap().unwrap();
    assert_eq!((pull.number, pull.commit), (7, commit(head)));
    assert_eq!(fake.power(), "asleep", "the published task did not park");
}

fn request(head: &str, feedback: &str) -> correction::Input {
    correction::Input {
        head_sha: commit(head),
        feedback: feedback.into(),
        request_id: Uuid::new_v4(),
    }
}

#[laravel::test(app = app)]
async fn interactive_request_changes_is_refused_while_the_task_is_edited(_app: Application) {
    let group = interactive_idle().await;
    store::progress(group.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    let fake = fake("awake").await;
    let refused = correction::request(fake.host(), group.id, request(HEAD, "Make it blue."))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "tasks.not_correctable");
    no_subtasks(group.id).await;
    assert_eq!(fixups(group.id).await, Vec::<(String, bool, bool)>::new());
    assert_eq!(
        corrections(group.id).await,
        Vec::<(Option<String>, bool)>::new()
    );
    assert!(matches!(
        store::workflow(group.id).await.unwrap().unwrap().step,
        Step::InteractiveIdle { .. }
    ));
}

#[laravel::test(app = app)]
async fn task_review_boundary_interactive_correction_republishes_it(_app: Application) {
    let group = interactive_published().await;
    let mut prior = store::workflow(group.id).await.unwrap().unwrap();
    prior.preserve_pr_body = true;
    store::save(group.id, &prior).await.unwrap();
    let reviewer = store::agent_for(group.id, Role::Reviewer).await.unwrap();
    let bind = |id: &str| AcceptedTaskTurn {
        environment_id: "env".into(),
        thread_id: format!("mcp:review:{id}"),
        run_id: id.into(),
    };
    store::accept(reviewer, &bind("old")).await.unwrap();
    let check = |head: &str| task_checks::Observation {
        objective_results: vec![],
        handoff: 1,
        commit: commit(head),
        kind: task_checks::Kind::Command,
        status: "passed".into(),
        exit_code: Some(0),
        summary: "ok".into(),
        failure: None,
        report: None,
        output: None,
    };
    let fake = fake("awake").await;
    correction::request(
        fake.host(),
        group.id,
        request(HEAD, "Make the button blue."),
    )
    .await
    .unwrap();
    settle(&fake).await;

    // No subtask: the round's implementer turn went on the task itself, with the requested change.
    no_subtasks(group.id).await;
    let workflow = top_level_round(group.id, "correction:1", HEAD).await;
    assert!(!workflow.preserve_pr_body);
    assert!(turn_accepted(&workflow), "{:?}", workflow.step);
    assert_eq!(turns(&fake), 1);
    let prompt = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains("Make the button blue."), "{prompt}");
    assert!(prompt.contains(HEAD), "{prompt}");
    assert_eq!(
        fixups(group.id).await,
        [("correction:1".to_owned(), false, false)]
    );
    assert!(feedback::pending(group.id).await.unwrap());
    // While the round runs, another request is refused.
    let refused = correction::request(fake.host(), group.id, request(HEAD, "Again."))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "tasks.not_correctable");

    // A rejection keeps the round on the task itself, the requested change still in view.
    checked_delivery(group.id, workflow, commit(NEW), &check(NEW))
        .await
        .unwrap();
    assert!(
        store::agent(reviewer)
            .await
            .unwrap()
            .conversation_id
            .is_none()
    );
    store::accept(reviewer, &bind("new")).await.unwrap();
    reviewed(group.id, "changes_requested", NEW).await;
    no_subtasks(group.id).await;
    top_level_round(group.id, "correction:1", HEAD).await;
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            prompt: Some(prompt),
            ..
        },
        ..
    }) = &store::workflow(group.id).await.unwrap().unwrap().step
    else {
        panic!("expected the implementer's next turn")
    };
    assert!(prompt.contains("Make the button blue."), "{prompt}");

    // The approval completes the fix-up and records the correction's candidate and approval.
    checked_delivery(
        group.id,
        store::workflow(group.id).await.unwrap().unwrap(),
        commit(NEWER),
        &check(NEWER),
    )
    .await
    .unwrap();
    // The next candidate is reviewed in a conversation of its own, never with the earlier transcript.
    assert!(
        store::agent(reviewer)
            .await
            .unwrap()
            .conversation_id
            .is_none()
    );
    store::accept(reviewer, &bind("newer")).await.unwrap();
    reviewed(group.id, "approved", NEWER).await;
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert!(matches!(&workflow.step, Step::Approved(head) if *head == commit(NEWER)));
    assert_eq!(workflow.feedback_source, None);
    assert_eq!(
        fixups(group.id).await,
        [("correction:1".to_owned(), false, true)]
    );
    assert!(!feedback::pending(group.id).await.unwrap());
    assert_eq!(
        corrections(group.id).await,
        [(Some(NEWER.to_owned()), true)]
    );
    let approval: Option<String> = tasks_store::sql(
        "SELECT approval_id FROM task_corrections WHERE task_id = ?1 AND round = 1",
    )
    .unwrap()
    .bind(group.id)
    .scalar()
    .await
    .unwrap();
    assert_eq!(approval, workflow.review_approval_id);
    assert_eq!(
        tasks::status_of(&tasks::find(group.id).await.unwrap()).unwrap(),
        TaskStatus::WaitingForReview
    );

    // The approval goes to the same pull request: the branch is pushed forward and pull request 7 carries it.
    let before = fake.calls().len();
    republished(&fake, group.id, NEWER).await;
    let calls = fake.calls()[before..].to_vec();
    assert!(calls.contains(&"push_task_branch"), "{calls:?}");
    assert!(calls.contains(&"ready_task_pull_request"), "{calls:?}");
    no_subtasks(group.id).await;
}

#[laravel::test(app = app)]
async fn interactive_annotator_batch_on_the_open_pull_request_is_a_correction_without_subtasks(
    _app: Application,
) {
    let group = interactive_published().await;
    let fake = fake("awake").await;
    let first = annotation::arrive(&fake.host(), 1, "batch-a", "Fix the footer.", || async {
        Ok(group.id)
    })
    .await
    .unwrap();
    assert_eq!(first.route, Route::Created);

    let late = annotation::arrive(&fake.host(), 1, "batch-b", NOTE, || async { Ok(0) })
        .await
        .unwrap();
    assert_eq!(
        (late.route, late.stage),
        (Route::Correction, Some(Stage::PullRequestOpen))
    );
    settle(&fake).await;
    no_subtasks(group.id).await;
    assert_eq!(
        fixups(group.id).await,
        [("correction:1".to_owned(), false, false)]
    );
    let workflow = top_level_round(group.id, "correction:1", HEAD).await;
    assert!(turn_accepted(&workflow), "{:?}", workflow.step);
    let prompt = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains(NOTE), "{prompt}");

    reviewed(group.id, "approved", NEW).await;
    assert_eq!(
        fixups(group.id).await,
        [("correction:1".to_owned(), false, true)]
    );
    assert_eq!(corrections(group.id).await, [(Some(NEW.to_owned()), true)]);
    republished(&fake, group.id, NEW).await;
    no_subtasks(group.id).await;
}

fn red_ci(head: &str) -> GitHubFeedback {
    GitHubFeedback {
        repository: "acme/shop".into(),
        source: FeedbackSource::Checks(commit(head)),
        reviewer: 0,
        url: "https://github.com/acme/shop/actions/runs/1".into(),
        body: "test failed".into(),
        location: None,
        commit: Some(commit(head)),
        eviction: None,
    }
}

fn review_comment(id: u64) -> GitHubFeedback {
    GitHubFeedback {
        source: FeedbackSource::Review(id),
        url: format!("https://github.com/acme/shop/pull/7#review-{id}"),
        body: format!("Handle case {id}."),
        ..feedback()
    }
}

#[laravel::test(app = app)]
async fn interactive_github_feedback_and_red_ci_run_on_the_task_without_subtasks(
    _app: Application,
) {
    let group = interactive_published().await;
    let fake = fake("awake").await;
    let host = fake.host();

    // Trusted review feedback runs a round on the task itself.
    assert_eq!(
        record_feedback(group.id, review_comment(5)).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    dispatch_feedback(&*host, group.id).await.unwrap();
    no_subtasks(group.id).await;
    assert!(turn_accepted(
        &top_level_round(group.id, "review:5", HEAD).await
    ));
    // The same source again waits for its round; another waits behind it, with no subtask either.
    assert_eq!(
        record_feedback(group.id, review_comment(5)).await.unwrap(),
        FeedbackAdmission::Pending
    );
    assert_eq!(
        record_feedback(group.id, review_comment(6)).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    no_subtasks(group.id).await;
    top_level_round(group.id, "review:5", HEAD).await;

    // The approval completes review:5 and starts review:6 after the approved head.
    reviewed(group.id, "approved", NEW).await;
    no_subtasks(group.id).await;
    let workflow = top_level_round(group.id, "review:6", NEW).await;
    assert!(turn_pending(&workflow));
    dispatch_feedback(&*host, group.id).await.unwrap();
    let prompt = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains("Handle case 6."), "{prompt}");
    reviewed(group.id, "approved", NEWER).await;
    assert_eq!(
        fixups(group.id).await,
        [
            ("review:5".to_owned(), false, true),
            ("review:6".to_owned(), false, true)
        ]
    );
    assert!(!feedback::pending(group.id).await.unwrap());
    // A completed source is ignored.
    assert_eq!(
        record_feedback(group.id, review_comment(5)).await.unwrap(),
        FeedbackAdmission::Ignored
    );
    republished(&fake, group.id, NEWER).await;

    // Red CI runs rounds on the task itself up to the limit, then flags check_failed.
    let heads = [
        NEWER,
        "3333333333333333333333333333333333333333",
        "4444444444444444444444444444444444444444",
        "5555555555555555555555555555555555555555",
    ];
    for (round, pair) in (1..).zip(heads.windows(2)) {
        assert_eq!(
            record_feedback(group.id, red_ci(pair[0])).await.unwrap(),
            FeedbackAdmission::Recorded
        );
        // Red CI acts only while the task waits on its pull request, never on a running round.
        assert_eq!(
            record_feedback(group.id, red_ci(pair[0])).await.unwrap(),
            FeedbackAdmission::Ignored
        );
        dispatch_feedback(&*host, group.id).await.unwrap();
        // The parked task wakes first; the end of its wake sends the turn, which charges the round.
        woken(&fake).await;
        let source = FeedbackSource::Checks(commit(pair[0])).key();
        assert!(turn_accepted(
            &top_level_round(group.id, &source, pair[0]).await
        ));
        assert_eq!(feedback::red_rounds(group.id).await.unwrap(), round);
        reviewed(group.id, "approved", pair[1]).await;
        republished(&fake, group.id, pair[1]).await;
        // The same red CI again, once its round is done, is ignored.
        assert_eq!(
            record_feedback(group.id, red_ci(pair[0])).await.unwrap(),
            FeedbackAdmission::Ignored
        );
    }
    no_subtasks(group.id).await;
    assert_eq!(feedback::red_rounds(group.id).await.unwrap(), 3);
    assert_eq!(
        record_feedback(group.id, red_ci(heads[3])).await.unwrap(),
        FeedbackAdmission::Ignored
    );
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::CheckFailed)
    );
    assert_eq!(feedback::red_rounds(group.id).await.unwrap(), 3);
    no_subtasks(group.id).await;
}

#[laravel::test(app = app)]
async fn interactive_github_feedback_and_red_ci_are_ignored_while_the_task_is_edited(
    _app: Application,
) {
    let group = interactive_idle().await;
    store::progress(group.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    let before = serde_json::to_string(&store::workflow(group.id).await.unwrap().unwrap()).unwrap();
    for input in [review_comment(5), red_ci(HEAD)] {
        assert!(!admits_feedback(group.id, &input).await.unwrap());
        assert_eq!(
            record_feedback(group.id, input).await.unwrap(),
            FeedbackAdmission::Ignored
        );
    }
    no_subtasks(group.id).await;
    assert_eq!(fixups(group.id).await, Vec::<(String, bool, bool)>::new());
    assert_eq!(
        serde_json::to_string(&store::workflow(group.id).await.unwrap().unwrap()).unwrap(),
        before
    );
}

#[laravel::test(app = app)]
async fn interactive_annotator_batch_held_mid_finish_waits_through_a_rejection_then_corrects_the_pull_request(
    _app: Application,
) {
    let group = interactive_idle().await;
    let fake = fake("awake").await;
    annotation::arrive(&fake.host(), 1, "batch-a", "Fix the footer.", || async {
        Ok(group.id)
    })
    .await
    .unwrap();
    // task:finish froze candidate HEAD, which its reviewer now reviews.
    let mut workflow = queue(&group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    workflow.interactive = Some(finished(1));
    store::save(group.id, &workflow).await.unwrap();
    let frozen = serde_json::to_string(&workflow).unwrap();

    let late = annotation::arrive(&fake.host(), 1, "batch-b", NOTE, || async { Ok(0) })
        .await
        .unwrap();
    assert_eq!(
        late,
        Arrival {
            task: group.id,
            route: Route::Held,
            stage: Some(Stage::Finishing),
            replayed: false,
            carried: Vec::new(),
        }
    );
    crate::retries::scheduled().await.unwrap();
    assert_eq!(annotation::held(group.id).await.unwrap(), ["batch-b"]);
    assert_eq!(
        serde_json::to_string(&store::workflow(group.id).await.unwrap().unwrap()).unwrap(),
        frozen
    );
    assert_eq!(turns(&fake), 0);

    // The review rejects the candidate: the implementer's next turn is part of Finish, so the batch stays held.
    reviewed(group.id, "changes_requested", HEAD).await;
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert!(turn_pending(&workflow));
    assert_eq!(
        workflow
            .interactive
            .as_ref()
            .and_then(|state| state.finished_commit.clone()),
        Some(commit(HEAD))
    );
    assert_eq!(
        annotation::stage(&tasks::find(group.id).await.unwrap())
            .await
            .unwrap(),
        Stage::Finishing
    );
    assert_eq!(annotation::drain(&fake.host(), group.id).await.unwrap(), 0);
    assert_eq!(annotation::held(group.id).await.unwrap(), ["batch-b"]);
    assert_eq!(
        corrections(group.id).await,
        Vec::<(Option<String>, bool)>::new()
    );

    // The repaired candidate is approved and published: the batch goes as a correction round on the open pull request.
    reviewed(group.id, "approved", NEW).await;
    assert_eq!(
        corrections(group.id).await,
        Vec::<(Option<String>, bool)>::new()
    );
    republished(&fake, group.id, NEW).await;
    crate::retries::scheduled().await.unwrap();
    woken(&fake).await;
    assert_eq!(
        annotation::held(group.id).await.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(corrections(group.id).await, [(None, false)]);
    no_subtasks(group.id).await;
    let workflow = top_level_round(group.id, "correction:1", NEW).await;
    assert!(turn_accepted(&workflow), "{:?}", workflow.step);
    let prompt = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains(NOTE), "{prompt}");
}

// ---- a Linux interactive task's end and its preview ----

/// `task` owns the Project's annotator reservation.
async fn reserve(task: i64) {
    tasks_store::sql(
        "INSERT INTO task_project_reservations (project_id, kind, task_id, batch_id, acquired_at)
         VALUES (1, 'annotator', ?1, 'batch-a', ?2)",
    )
    .unwrap()
    .bind(task)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

async fn owner() -> Option<i64> {
    reservation::owner(1, reservation::Kind::Annotator)
        .await
        .unwrap()
        .map(|owner| owner.task)
}

fn destroys(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|call| **call == "instance_destroy")
        .count()
}

/// The task's Linux copy serves its private preview: its domain and a live private Route to it.
fn serve_preview(fake: &Fake) -> String {
    let domain = format!("{NAME}.{PREVIEW_SUFFIX}");
    let served = domain.clone();
    *fake.instance_override.lock().unwrap() = Some(Box::new(move |facts: &mut InstanceFacts| {
        facts.domain = Some(served.clone());
    }));
    *fake.preview_route.lock().unwrap() = Some(RouteFacts {
        id: 3,
        domain: domain.clone(),
        node: "dev".into(),
        upstream: None,
        publication: "private".into(),
        instance_id: Some(INSTANCE),
        restricted_proxy: None,
        status: "active".into(),
    });
    format!("https://{domain}")
}

/// A Linux interactive task: its copy has no macOS host and serves its preview, and it owns the annotator reservation.
async fn linux_interactive(fake: &Fake, group: &Row) -> tasks_store::TaskInstance {
    let binding = tasks_store::task_instance(group.id).await.unwrap().unwrap();
    assert!(binding.host.is_none());
    assert!(group.mode.is_manual());
    let url = serve_preview(fake);
    reserve(group.id).await;
    let preview = lifecycle::preview(fake, group, &binding)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((preview.url, preview.node), (url, "dev".to_owned()));
    binding
}

async fn ended_preview(fake: &Fake, task: i64, binding: &tasks_store::TaskInstance) {
    let task = tasks::find(task).await.unwrap();
    assert!(task.ended_at.is_some());
    assert!(
        lifecycle::preview(fake, &task, binding)
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = app)]
async fn interactive_linux_cancel_removes_the_copy_releases_the_annotator_and_ends_the_preview(
    _app: Application,
) {
    let group = interactive_idle().await;
    let fake = fake("awake").await;
    let binding = linux_interactive(&fake, &group).await;
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        crate::teardown::Check::Work,
    )
    .await
    .unwrap();
    assert_eq!(destroys(&fake), 1);
    assert_eq!(owner().await, None);
    ended_preview(&fake, group.id, &binding).await;
}

#[laravel::test(app = app)]
async fn interactive_linux_merge_removes_the_copy_releases_the_annotator_and_ends_the_preview(
    _app: Application,
) {
    let group = interactive_published().await;
    let fake = fake("awake").await;
    let binding = linux_interactive(&fake, &group).await;
    crate::merged::PullRequests
        .merged(
            group.project_id,
            7,
            Some("main".into()),
            Some(commit(HEAD)),
            None,
            Some(Utc::now()),
        )
        .await
        .unwrap();
    assert_eq!(owner().await, None);
    for _ in 0..600 {
        if tasks::find(group.id).await.unwrap().ended_at.is_some()
            && tasks_store::task_instance(group.id)
                .await
                .unwrap()
                .is_none()
        {
            break;
        }
        settle(&fake).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(destroys(&fake), 1);
    ended_preview(&fake, group.id, &binding).await;
}

#[laravel::test(app = app)]
async fn interactive_linux_end_held_for_unsaved_work_keeps_the_copy_and_the_preview(
    _app: Application,
) {
    let group = interactive_idle().await;
    let fake = fake("awake").await;
    let binding = linux_interactive(&fake, &group).await;
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[checkout_row(
            orbit_proto::INSTANCE_WORKSPACE,
            &["src/lib.rs"],
            0,
            0,
        )],
    )));
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        crate::teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, crate::teardown::HELD);
    assert_eq!(destroys(&fake), 0);
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(owner().await, Some(group.id));
    let task = tasks::find(group.id).await.unwrap();
    assert!(task.ended_at.is_none());
    assert!(
        lifecycle::preview(&*fake.host(), &task, &binding)
            .await
            .unwrap()
            .is_some()
    );
}

#[laravel::test(app = app)]
async fn task_objective_restart_drains_one_historical_repair_into_the_warm_parent(
    _app: Application,
) {
    let group = interactive_published().await;
    let task = group.id;
    let implementer = store::agent_for(task, Role::Implementer).await.unwrap();
    store::accept(
        implementer,
        &orbit_extension::AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "original-thread".into(),
            run_id: "original".into(),
        },
    )
    .await
    .unwrap();
    for (position, status) in [(1_i64, "completed"), (2, "todo")] {
        let child = tasks_store::sql(
            "INSERT INTO tasks(project_id,parent_id,position,status,title,brief,created_at,updated_at)
             SELECT project_id,id,?2,?3,'Repair',?4,created_at,updated_at FROM tasks WHERE id=?1 RETURNING id",
        )
        .unwrap()
        .bind(task)
        .bind(position)
        .bind(status)
        .bind(format!("Repair {position}"))
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap();
        tasks_store::sql(
            "INSERT INTO task_feedback_fixups(task_id,source,subtask_id) VALUES(?1,?2,?3)",
        )
        .unwrap()
        .bind(task)
        .bind(format!("review:{position}"))
        .bind(child)
        .statement()
        .await
        .unwrap();
    }
    upgrade_twice().await;
    assert!(!repair_allows_merge(task, &commit(HEAD)).await.unwrap());
    let fake = fake("awake").await;
    let host = fake.host();
    reconcile(&host).await.unwrap();
    let workflow = top_level_round(task, "review:2", HEAD).await;
    assert!(turn_accepted(&workflow));
    assert!(matches!(workflow.step,Step::Agent(active) if active.id==implementer));
    assert!(matches!(fake.targets.lock().unwrap().as_slice(),
        [rpc::TaskTurnTarget::Existing{thread_id} | rpc::TaskTurnTarget::Configure{thread_id,..}] if thread_id=="original-thread"));
    assert!(fake.prompts.lock().unwrap()[0].contains("Repair 2"));
    assert_eq!(
        record_feedback(task, review_comment(2)).await.unwrap(),
        FeedbackAdmission::Pending
    );
    dispatch_feedback(&*host, task).await.unwrap();
    assert_eq!(turns(&fake), 1);
    reviewed(task, "approved", NEW).await;
    upgrade_twice().await;
    assert_eq!(
        fixups(task).await,
        [
            ("review:1".into(), false, true),
            ("review:2".into(), false, true)
        ]
    );
    assert_eq!(tasks_store::subtasks(task).await.unwrap().len(), 2);
    assert_eq!(
        record_feedback(task, review_comment(2)).await.unwrap(),
        FeedbackAdmission::Ignored
    );
    assert_eq!(turns(&fake), 1);
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_adopts_an_already_dispatched_repair_once(_app: Application) {
    let task = interactive_published().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    record_feedback(task, review_comment(5)).await.unwrap();
    dispatch_feedback(&*host, task).await.unwrap();
    let accepted = top_level_round(task, "review:5", HEAD).await;
    assert!(turn_accepted(&accepted));

    // The old workflow kept its dispatch and base on the group, with the source on the child.
    let child = tasks_store::sql(
        "INSERT INTO tasks(project_id,parent_id,position,status,title,brief,created_at,updated_at)
         SELECT project_id,id,1,'running','Repair','Fix it',created_at,updated_at FROM tasks WHERE id=?1 RETURNING id",
    )
    .unwrap()
    .bind(task)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    for sql in [
        "UPDATE task_feedback_fixups SET subtask_id=?2,brief=NULL WHERE task_id=?1",
        "UPDATE task_workflows SET state=json_set(json_remove(state,'$.keeps_history','$.review.history'),'$.work',?2,'$.feedback_source',NULL) WHERE task_id=?1",
    ] {
        tasks_store::sql(sql)
            .unwrap()
            .bind(task)
            .bind(child)
            .statement()
            .await
            .unwrap();
    }
    upgrade_twice().await;
    let adopted = top_level_round(task, "review:5", HEAD).await;
    assert_eq!(json!(adopted.step), json!(accepted.step));
    assert_eq!(
        feedback::request(task, "review:5")
            .await
            .unwrap()
            .as_deref(),
        Some("Fix it")
    );
    dispatch_feedback(&*host, task).await.unwrap();
    reviewed(task, "approved", NEW).await;
    assert!(!feedback::pending(task).await.unwrap());
    assert_eq!(turns(&fake), 1);
}

/// Dispatch with the pre-cutover prompt, then restore the child scope and its
/// parent's stored command before the Hub restarts.
async fn dispatched_legacy_repair(
    fake: &Arc<Fake>,
    checked_commit: Option<&str>,
    command: &str,
) -> (i64, String, String) {
    let mut group = task_with_instance().await;
    let task = group.id;
    publication(task, HEAD).await;
    let role = if let Some(sha) = checked_commit {
        // The child's review-only delivery passed verification with no parent commands.
        use super::super::review_guard_tests as rounds;
        let initial = queue(&group, Role::Implementer, None, "Repair")
            .await
            .unwrap();
        store::save(task, &initial).await.unwrap();
        rounds::deliver(task, "child-delivery", &commit(sha)).await;
        assert!(rounds::run_check(task).await.is_none());
        Role::Reviewer
    } else {
        Role::Implementer
    };
    group.objectives = None;
    let candidate = (role == Role::Reviewer).then(|| commit(NEW));
    let mut workflow = queue(&group, role, candidate, "Repair checkout.")
        .await
        .unwrap();
    workflow.feedback_base = Some(commit(HEAD));
    let Step::Agent(active) = &mut workflow.step else {
        unreachable!()
    };
    let agent = active.id;
    let Turn::Pending {
        prompt: Some(prompt),
        ..
    } = &mut active.turn
    else {
        unreachable!()
    };
    *prompt = format!(
        "Repair checkout.\n\nTask: Work\nFix checkout\n\nSubtask: Repair\nFix checkout\n\nDeliverables:\n{}\n",
        review_only()
    );
    store::save(task, &workflow).await.unwrap();
    dispatch_with_host(&fake.host(), task).await.unwrap();
    let thread = thread_of(task).await;
    let first = fake.request_ids.lock().unwrap()[0].to_string();
    let original = fake.prompts.lock().unwrap()[0].clone();
    assert!(original.contains("github-feedback") && original.contains(&first));
    assert!(!original.contains("checkout-tests") && !original.contains("objective_evidence"));
    let status = if role == Role::Reviewer {
        // The reviewer already used the old reminder before the upgrade.
        let mut saved = store::workflow(task).await.unwrap().unwrap();
        let Step::Agent(active) = &mut saved.step else {
            unreachable!()
        };
        active.nudged = true;
        active.queue_prompt(format!("Write the review receipt for {NEW} now."));
        store::save(task, &saved).await.unwrap();
        dispatch_with_host(&fake.host(), task).await.unwrap();
        "reviewing"
    } else {
        "running"
    };
    let child = legacy_repair(task, status, review_only()).await;
    tasks_store::sql("UPDATE task_agents SET scope='per_subtask', scope_id=?2 WHERE id=?1")
        .unwrap()
        .bind(agent)
        .bind(child)
        .statement()
        .await
        .unwrap();
    if role == Role::Reviewer {
        for sql in [
            "UPDATE task_handoffs SET work_id=?2 WHERE task_id=?1 AND kind='delivery'",
            "UPDATE task_checks SET work_id=?2 WHERE task_id=?1",
        ] {
            tasks_store::sql(sql)
                .unwrap()
                .bind(task)
                .bind(child)
                .statement()
                .await
                .unwrap();
        }
    }
    let commands = json!([{"id":"checkout-tests","type":"command","description":"Verify checkout",
        "command":command,"directory":"shop"}]);
    tasks_store::sql("UPDATE tasks SET deliverables=?2 WHERE id=?1")
        .unwrap()
        .bind(task)
        .bind(commands.to_string())
        .statement()
        .await
        .unwrap();
    let mut before = json!(store::workflow(task).await.unwrap().unwrap().step);
    if role == Role::Reviewer {
        assert_eq!(before["Agent"]["nudged"], true);
        before["Agent"]["nudged"] = json!(false);
    }
    let sent = turns(fake);
    upgrade_twice().await;
    let adopted = store::workflow(task).await.unwrap().unwrap();
    assert_eq!(json!(adopted.step), before);
    assert_eq!(adopted.feedback_source.as_deref(), Some("review:9"));
    assert_eq!(adopted.feedback_base, Some(commit(HEAD)));
    dispatch_feedback(&*fake.host(), task).await.unwrap();
    assert_eq!(turns(fake), sent);
    (task, thread, first)
}

fn checkout_approval() -> Value {
    json!({"verdict":"approved","commit":NEW,"blocking_findings":[],
        "title":"Checkout","body":"Fixed the cart.",
        "objective_evidence":[{"id":"checkout-tests","evidence":"Checked the cart."}]})
}

async fn settle_receipt(fake: &Arc<Fake>, thread: &str, run: &str, handoff: &str, receipt: &Value) {
    Box::pin(end_turn(
        fake,
        thread,
        run,
        &[(handoff, ReceiptFile::Present(receipt.to_string()))],
    ))
    .await;
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_settles_legacy_delivery_on_one_fresh_reminder(_app: Application) {
    let fake = fake("awake").await;
    let (task, thread, first) =
        Box::pin(dispatched_legacy_repair(&fake, None, "test -f cart")).await;
    let mut delivery =
        json!({"candidate_commit":NEW,"check_results":[],"verification_summary":"Fixed checkout."});
    settle_receipt(&fake, &thread, "run-1", &first, &delivery).await;
    assert_eq!(turns(&fake), 2);
    assert_eq!(thread_of(task).await, thread);
    assert_eq!(fake.check_operations(), Vec::<Uuid>::new());
    assert!(!store::has_handoffs(task).await.unwrap());
    let reminder = fake.prompts.lock().unwrap()[1].clone();
    let second = handoff_in(&reminder);
    assert_ne!(first, second);
    assert!(reminder.contains(&first));
    crate::objective::run_upgrade().await;
    let saved = store::workflow(task).await.unwrap().unwrap();
    assert!(
        matches!(saved.step, Step::Agent(active) if active.nudged && active.handoffs == [first.as_str(), second.as_str()])
    );
    for text in [
        "checkout-tests",
        "Verify checkout",
        "objective_evidence",
        "nonblank evidence",
        "delivery receipt",
    ] {
        assert!(reminder.contains(text), "{text}");
    }
    assert!(!reminder.contains("test -f cart") && !reminder.contains("shop"));
    assert!(!reminder.contains("Repair checkout."));
    assert_eq!(fixups(task).await, [("review:9".into(), false, false)]);
    fake.check_results
        .lock()
        .unwrap()
        .push_back(Ok(serde_json::from_value(json!({
            "exit_code":0,"output":"ok","objective_results":[
                {"id":"checkout-tests","status":"passed","exit_code":0,"output":"ok","seconds":0.1}]
        }))
        .unwrap()));
    delivery["objective_evidence"] =
        json!([{"id":"checkout-tests","evidence":"Restored the cart."}]);
    settle_receipt(&fake, &thread, "run-2", &second, &delivery).await;
    wait_for_publication().await;
    assert_eq!(fake.check_operations().len(), 1);
    let calls = fake.check_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].candidate, commit(NEW));
    assert_eq!(calls[0].objectives[0].id, "checkout-tests");
    assert_eq!(calls[0].objectives[0].command, "test -f cart");
    assert_eq!(calls[0].objectives[0].directory.as_deref(), Some("shop"));
    let reviewer = thread_of(task).await;
    assert!(reviewer.starts_with(rpc::REVIEW_THREAD));
    let review_id = fake.request_ids.lock().unwrap()[2].to_string();
    settle_receipt(&fake, &reviewer, "run-3", &review_id, &checkout_approval()).await;
    observe_ci(task, &commit(NEW), CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(task, &commit(NEW), None))
            .await
            .unwrap()
    );
    assert_eq!(
        approved_review(task).await.unwrap().unwrap().commit,
        commit(NEW)
    );
    assert_eq!(fixups(task).await, [("review:9".into(), false, true)]);
    assert_eq!(
        record_feedback(task, review_comment(9)).await.unwrap(),
        FeedbackAdmission::Ignored
    );
    dispatch_feedback(&*fake.host(), task).await.unwrap();
    assert_eq!(turns(&fake), 3);
    assert_eq!(tasks_store::subtasks(task).await.unwrap().len(), 1);
    assert!(tasks::find(task).await.unwrap().attention.is_none());
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_reminds_a_legacy_reviewer_on_the_same_commit(_app: Application) {
    let fake = fake("awake").await;
    let (task, thread, first) =
        Box::pin(dispatched_legacy_repair(&fake, Some(NEW), "test -f cart")).await;
    let mut old = checkout_approval();
    old.as_object_mut().unwrap().remove("objective_evidence");
    assert_eq!(turns(&fake), 2);
    let prior = fake.request_ids.lock().unwrap()[1].to_string();
    settle_receipt(&fake, &thread, "run-2", &prior, &old).await;
    assert_eq!(turns(&fake), 3);
    assert_eq!(thread_of(task).await, thread);
    let reminder = fake.prompts.lock().unwrap()[2].clone();
    for text in [
        NEW,
        "checkout-tests",
        "test -f cart",
        "shop",
        "Independently assess",
        "objective_evidence",
        "orbit_review_receipt",
    ] {
        assert!(reminder.contains(text), "{text}");
    }
    assert!(!should_publish(task).await.unwrap());
    let fresh = fake.request_ids.lock().unwrap()[2].to_string();
    assert_ne!(first, fresh);
    assert_ne!(prior, fresh);
    fake.check_results
        .lock()
        .unwrap()
        .push_back(Ok(serde_json::from_value(json!({
            "exit_code":0,"output":"ok","objective_results":[
                {"id":"checkout-tests","status":"passed","exit_code":0,"output":"ok","seconds":0.1}]
        }))
        .unwrap()));
    settle_receipt(&fake, &thread, "run-3", &fresh, &checkout_approval()).await;
    wait_for_publication().await;
    assert_eq!(fake.check_operations().len(), 1);
    assert_eq!(fixups(task).await, [("review:9".into(), false, false)]);
    assert!(!should_publish(task).await.unwrap());
    let reviewer = thread_of(task).await;
    assert_ne!(reviewer, thread);
    assert!(fake.prompts.lock().unwrap()[3].contains("Objective checkout-tests: passed"));
    let id = fake.request_ids.lock().unwrap()[3].to_string();
    settle_receipt(&fake, &reviewer, "run-4", &id, &checkout_approval()).await;
    observe_ci(task, &commit(NEW), CiOutcome::Green, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(task, &commit(NEW), None))
            .await
            .unwrap()
    );
    assert_eq!(fixups(task).await, [("review:9".into(), false, true)]);
    assert_eq!(
        approved_review(task).await.unwrap().unwrap().commit,
        commit(NEW)
    );
    assert_eq!(turns(&fake), 4);
    assert_eq!(fake.check_operations().len(), 1);
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_child_approval_cannot_bypass_parent_command(_app: Application) {
    let fake = fake("awake").await;
    let (task, thread, _) = Box::pin(dispatched_legacy_repair(&fake, Some(NEW), "exit 7")).await;
    let prior = fake.request_ids.lock().unwrap()[1].to_string();
    fake.check_results
        .lock()
        .unwrap()
        .push_back(Ok(serde_json::from_value(json!({
            "exit_code":7,"output":"","objective_results":[
                {"id":"checkout-tests","status":"failed","exit_code":7,"output":"","seconds":0.1}]
        }))
        .unwrap()));
    settle_receipt(&fake, &thread, "run-2", &prior, &checkout_approval()).await;
    settle(&fake).await;
    let calls = fake.check_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].candidate, commit(NEW));
    assert_eq!(
        json!(calls[0].objectives),
        json!([{"id":"checkout-tests","command":"exit 7","directory":"shop"}])
    );
    let checks = task_checks::list(task, None).await.unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["status"], "passed");
    assert_eq!(checks[0]["objective_results"], json!([]));
    assert_eq!(checks[1]["handoff_id"], checks[0]["handoff_id"]);
    assert_eq!(checks[1]["subtask_id"], checks[0]["subtask_id"]);
    assert_eq!(checks[1]["exit_code"], 7);
    assert!(
        fake.prompts.lock().unwrap()[2].contains("Objective checkout-tests: failed, exit code 7")
    );
    assert_eq!(fixups(task).await, [("review:9".into(), false, false)]);
    assert!(approved_review(task).await.unwrap().is_none());
    assert!(!should_publish(task).await.unwrap());
    assert_eq!(
        publish::pull_request(task).await.unwrap().unwrap().commit,
        commit(HEAD)
    );
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_holds_review_without_matching_delivery(_app: Application) {
    use super::super::review_guard_tests as rounds;
    let fake = fake("awake").await;
    let (task, thread, _) = Box::pin(dispatched_legacy_repair(&fake, Some(NEWER), "exit 7")).await;
    let prior = fake.request_ids.lock().unwrap()[1].to_string();
    settle_receipt(&fake, &thread, "run-2", &prior, &checkout_approval()).await;
    assert_eq!(rounds::flagged(task).await.unwrap().0, "check_failed");
    assert_eq!(fake.check_operations(), Vec::<Uuid>::new());
    assert_eq!(fixups(task).await, [("review:9".into(), false, false)]);
    assert!(!should_publish(task).await.unwrap());
    assert!(rounds::start(task).await);
    let prompt = rounds::implementer_prompt(task).await;
    assert!(prompt.contains(NEW) && prompt.contains("checkout-tests"));
}

/// Restore the pre-cutover representation, including the work that owns the verdict.
/// The parent's command passes, so a child-only check must not disappear behind it.
async fn legacy_repair(task: i64, status: &str, criteria: Value) -> i64 {
    let child = super::super::tests::insert_task(Some((task, 1))).await.id;
    tasks_store::sql("UPDATE tasks SET status=?2, deliverables=?3 WHERE id=?1")
        .unwrap()
        .bind(child)
        .bind(status)
        .bind(criteria.to_string())
        .statement()
        .await
        .unwrap();
    tasks_store::sql(r#"UPDATE tasks SET objectives=NULL, deliverables='[{"id":"test","type":"command","description":"Test","command":"true","directory":"."}]' WHERE id=?1"#)
        .unwrap().bind(task).statement().await.unwrap();
    tasks_store::sql(
        "INSERT INTO task_feedback_fixups(task_id,source,subtask_id) VALUES(?1,'review:9',?2)
        ON CONFLICT(task_id,source) DO UPDATE SET brief=NULL,subtask_id=?2",
    )
    .unwrap()
    .bind(task)
    .bind(child)
    .statement()
    .await
    .unwrap();
    if status != "todo" {
        for statement in [
            "UPDATE task_workflows SET state=json_set(json_remove(state,'$.keeps_history','$.review.history'),'$.work',?2,'$.feedback_source',NULL) WHERE task_id=?1",
            "UPDATE task_handoffs SET work_id=?2 WHERE task_id=?1 AND id=coalesce(
                (SELECT json_extract(state,'$.step.Checking.handoff') FROM task_workflows WHERE task_id=?1),
                (SELECT max(id) FROM task_handoffs WHERE task_id=?1 AND kind='review'))",
        ] {
            tasks_store::sql(statement)
                .unwrap()
                .bind(task)
                .bind(child)
                .statement()
                .await
                .unwrap();
        }
    }
    child
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_blocks_a_pending_child_command(_app: Application) {
    let group = task_with_instance().await;
    let task = group.id;
    let mut workflow = queue(&group, Role::Implementer, None, "Implement")
        .await
        .unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: commit(HEAD),
        operation: None,
        corrected: false,
    };
    store::save(task, &workflow).await.unwrap();
    let criteria = json!([{"id":"repair","type":"command","description":"Check repair","command":"exit 7","directory":"."}]);
    let child = legacy_repair(task, "todo", criteria.clone()).await;
    upgrade_twice().await;
    let saved = tasks::find(task).await.unwrap();
    assert_eq!(
        json!(tasks::find(child).await.unwrap().deliverables),
        criteria
    );
    assert_eq!(
        saved.attention.unwrap().reason,
        AttentionReason::CheckFailed
    );
    assert!(saved.objectives.is_none());
    assert!(!repair_allows_merge(task, &commit(HEAD)).await.unwrap());
    let fake = fake("awake").await;
    check::start(
        &fake.host(),
        task,
        pending_check(task).await.unwrap().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(fake.check_operations(), Vec::<Uuid>::new());
    assert_eq!(fixups(task).await, [("review:9".into(), false, false)]);
}

fn review_only() -> Value {
    json!([{"id":"github-feedback","type":"review","description":"Verify the repair."}])
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_rechecks_a_rejected_repair_and_preserves_its_findings(
    _app: Application,
) {
    use super::super::{review_guard_tests as rounds, tests};
    let task = rounds::group_task().await.id;
    rounds::round(
        task,
        "initial",
        &commit(HEAD),
        &rounds::approval_of(&commit(HEAD)),
    )
    .await;
    tasks::transaction(begin_fixup(task, "review:9", "Repair the checkout."))
        .await
        .unwrap();
    let rejected = commit(NEW);
    rounds::round(
        task,
        "repair",
        &rejected,
        &rounds::changes_on(&rejected, "Empty carts crash."),
    )
    .await;
    let child = legacy_repair(task, "running", review_only()).await;
    upgrade_twice().await;
    let state = store::workflow(task).await.unwrap().unwrap();
    assert!(matches!(state.review.migrated, Some((work, Some(_))) if work == child));
    assert_eq!(state.review.rejected, Some(rejected.clone()));
    assert!(
        refusal_prompt(task, &rejected)
            .await
            .unwrap()
            .contains("Empty carts crash.")
    );
    let fixed = commit(NEWER);
    rounds::deliver(task, "redelivery", &fixed).await;
    let pending = pending_check(task).await.unwrap().unwrap();
    let checked = serde_json::from_value(json!({"exit_code":0,"output":"ok","objective_results":[
        {"id":"test","status":"passed","exit_code":0,"output":"ok","seconds":0.1}
    ]}))
    .unwrap();
    let run = task_checks::Run {
        kind: task_checks::Kind::Command,
        project: true,
        refusal: None,
    };
    let result = tasks::transaction(settle_and_record(
        task,
        pending.handoff_id,
        fixed.clone(),
        run,
        Ok(checked),
    ))
    .await
    .unwrap();
    assert!(result.0.is_none());
    let turn = tests::accept(task, "rereview", Role::Reviewer, "Empty carts crash.").await;
    tests::observe_receipt(
        task,
        &turn,
        "rereview",
        &rounds::approve_resolved(&fixed, &["F1"]),
    )
    .await;
    assert_eq!(approved_review(task).await.unwrap().unwrap().commit, fixed);
    assert_eq!(fixups(task).await, [("review:9".into(), false, true)]);
}

async fn legacy_approval() -> i64 {
    let group = task_with_instance().await;
    super::park_tests::approved(&group).await;
    legacy_repair(group.id, "completed", review_only()).await;
    super::conflict_tests::assessed_before_digests(group.id).await;
    group.id
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_publishes_only_the_held_repair_approval(_app: Application) {
    let task = legacy_approval().await;
    upgrade_twice().await;
    let fake = fake("awake").await;
    assert!(should_publish(task).await.unwrap());
    publish::release(&fake.host(), task).await.unwrap();
    assert_eq!(
        publish::pull_request(task).await.unwrap().unwrap().commit,
        commit(HEAD)
    );
    assert!(!should_publish(task).await.unwrap());
    let unrelated = super::super::tests::insert_task(Some((task, 2))).await;
    let reviewer = store::agent_for(task, Role::Reviewer).await.unwrap();
    store::handoff(
        task,
        unrelated.id,
        reviewer,
        "unrelated",
        Receipt::Review(&review("approved", HEAD)),
    )
    .await
    .unwrap();
    assert_eq!(
        approved_review(task).await.unwrap_err().code,
        "tasks.approval_unavailable"
    );
    assert!(
        crate::merge::approval(task, &commit(HEAD))
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_accepts_changes_on_a_published_repair(_app: Application) {
    let task = legacy_approval().await;
    publication(task, HEAD).await;
    upgrade_twice().await;
    assert!(!should_publish(task).await.unwrap());
    let fake = fake("awake").await;
    correction::request(fake.host(), task, request(HEAD, "Fix the header."))
        .await
        .unwrap();
    settle(&fake).await;
    assert_eq!(turns(&fake), 1);
    assert_eq!(
        fixups(task).await,
        [
            ("review:9".into(), false, true),
            ("correction:1".into(), false, false)
        ]
    );
    assert_eq!(tasks_store::subtasks(task).await.unwrap().len(), 1);
}

enum ApprovalArrival {
    Buffered,
    Live,
}

async fn unsafe_review(arrival: ApprovalArrival) {
    let group = task_with_instance().await;
    let task = group.id;
    let workflow = queue(
        &group,
        Role::Reviewer,
        Some(commit(HEAD)),
        "Review child one.",
    )
    .await
    .unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("missing reviewer")
    };
    let handoff = active.review_dispatch.unwrap().to_string();
    let thread = format!("{}{handoff}", rpc::REVIEW_THREAD);
    store::save(task, &workflow).await.unwrap();
    let fake = fake("awake").await;
    let host = fake.host();
    let approval = ReceiptFile::Present(
        json!({"verdict":"approved","commit":HEAD,
        "blocking_findings":[],"title":"First piece","body":"Only the first child finished."})
        .to_string(),
    );
    if matches!(arrival, ApprovalArrival::Buffered) {
        end_turn(&fake, &thread, "run-1", &[(&handoff, approval.clone())]).await;
        let pending = store::workflow(task).await.unwrap().unwrap();
        assert!(matches!(pending.step, Step::Agent(ActiveAgent {
            turn: Turn::Pending { ref buffered, .. }, .. }) if buffered.len()==2));
    } else {
        dispatch_with_host(&host, task).await.unwrap();
        assert_eq!(thread_of(task).await, thread);
        mark_turn_ended(task, Utc::now()).await;
    }
    let first = super::super::tests::insert_task(Some((task, 1))).await;
    super::super::tests::insert_task(Some((task, 2))).await;
    tasks_store::sql("UPDATE tasks SET objectives=NULL, status='reviewing' WHERE id IN (?1,?2)")
        .unwrap()
        .bind(task)
        .bind(first.id)
        .statement()
        .await
        .unwrap();
    tasks_store::sql(
        "UPDATE task_workflows SET state=json_set(state,'$.work',?2) WHERE task_id=?1",
    )
    .unwrap()
    .bind(task)
    .bind(first.id)
    .statement()
    .await
    .unwrap();
    upgrade_twice().await;
    let before = json!(store::workflow(task).await.unwrap());
    let sent = turns(&fake);
    reconcile(&host).await.unwrap();
    end_turn(&fake, &thread, "run-1", &[(&handoff, approval)]).await;
    dispatch_with_host(&host, task).await.unwrap();
    assert_eq!(json!(store::workflow(task).await.unwrap()), before);
    assert_eq!(
        tasks::find(task).await.unwrap().attention.unwrap().reason,
        AttentionReason::CheckFailed
    );
    assert_eq!(turns(&fake), sent);
    assert!(!store::has_handoffs(task).await.unwrap());
    assert!(!should_publish(task).await.unwrap());
    assert!(!publish::started(task).await.unwrap());
    assert!(!fake.calls().contains(&"push_task_branch"));
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_ignores_late_child_approval(_app: Application) {
    Box::pin(unsafe_review(ApprovalArrival::Live)).await;
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_holds_buffered_child_approval(_app: Application) {
    Box::pin(unsafe_review(ApprovalArrival::Buffered)).await;
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_preserves_custom_review_criteria_in_both_prompts(
    _app: Application,
) {
    let group = task_with_instance().await;
    let task = group.id;
    super::park_tests::approved(&group).await;
    let criterion = "Verify cancellation keeps the reservation.";
    legacy_repair(
        task,
        "todo",
        json!([
            {"type":"review","id":"cancel","description":criterion},
            {"type":"review","id":"retry","description":"Verify retries."}
        ]),
    )
    .await;
    upgrade_twice().await;
    let fake = fake("awake").await;
    reconcile(&fake.host()).await.unwrap();
    let implement = fake.prompts.lock().unwrap()[0].clone();
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let instruction = review_instruction(
        task,
        &commit(NEW),
        None,
        context::ConflictScope::Draft,
        None,
        None,
        workflow.feedback_source.as_deref(),
    )
    .await
    .unwrap();
    for prompt in [implement, instruction] {
        assert_eq!(prompt.matches(criterion).count(), 1);
        assert!(prompt.find(criterion).unwrap() < prompt.find("Verify retries.").unwrap());
    }
}

#[laravel::test(app = app)]
async fn task_objective_upgrade_rebuilds_the_migrated_delivery_check(_app: Application) {
    use super::super::review_guard_tests as rounds;
    let task = rounds::group_task().await.id;
    let candidate = commit(NEW);
    // An older parent check of this SHA must not substitute for the repair.
    rounds::round(
        task,
        "first",
        &candidate,
        &rounds::changes_on(&candidate, "Fix the first issue."),
    )
    .await;
    rounds::round(
        task,
        "second",
        &commit(HEAD),
        &rounds::approve_resolved(&commit(HEAD), &["F1"]),
    )
    .await;
    tasks::transaction(begin_fixup(task, "review:9", "Review the repair."))
        .await
        .unwrap();
    rounds::deliver(task, "child-delivery", &candidate).await;
    let child = legacy_repair(task, "running", review_only()).await;
    upgrade_twice().await;
    let pending = pending_check(task).await.unwrap().unwrap();
    assert_eq!(check::refusal(task, &pending).await.unwrap(), None);
    let checked = serde_json::from_value(json!({"exit_code":0,"output":"ok","objective_results":[
        {"id":"test","status":"passed","exit_code":0,"output":"verified","seconds":0.1}
    ]}))
    .unwrap();
    let run = task_checks::Run {
        kind: task_checks::Kind::Command,
        project: true,
        refusal: None,
    };
    let (failure, _) = tasks::transaction(settle_and_record(
        task,
        pending.handoff_id,
        candidate.clone(),
        run,
        Ok(checked),
    ))
    .await
    .unwrap();
    assert!(failure.is_none());
    let kept = task_checks::list(task, Some(child)).await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["handoff_id"], pending.handoff_id);
    let group = tasks::find(task).await.unwrap();
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let rebuilt = context::gather(&group, Some(&candidate), workflow.pins())
        .await
        .unwrap();
    let text = context::render(&rebuilt);
    assert!(
        text.contains(&format!("delivery handoff {} of {NEW}", pending.handoff_id)),
        "{text}"
    );
    assert!(text.contains("Objective test: passed"), "{text}");
    assert!(text.contains("Output: not kept"), "{text}");
}
