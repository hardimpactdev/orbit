//! A signed event or Tasks' periodic reconciliation that finds GitHub's mergeability unknown starts nothing and
//! keeps no timer: the next read decides (`task/resolve-conflicts`), while `task:resolve-conflicts` answers the refusal
//! to its caller. The checks run against the wake tests' fake Host and merge queue.

use orbit_extension::task_merge::{ConflictCheck, LivePullRequest};

use super::{park_tests::approved, *};
use crate::conflict;

/// A target commit older than `BASE`, the target's tip.
const OLD: &str = "0123456789abcdef0123456789abcdef01234569";

/// A published, approved task whose implementer delivered `HEAD`: only GitHub's answer decides a conflict round.
async fn published_for_a_round() -> Row {
    let group = task_with_instance().await;
    approved(&group).await;
    let implementer = store::agent_for(group.id, Role::Implementer).await.unwrap();
    store::accept(
        implementer,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "thread-impl".into(),
            run_id: "run-impl".into(),
        },
    )
    .await
    .unwrap();
    let delivery: Delivery = serde_json::from_value(json!({
        "candidate_commit": HEAD,
        "check_results": [],
        "objective_evidence":[{"id":"test","evidence":"Checked checkout"}],"verification_summary": "Ready.",
    }))
    .unwrap();
    store::handoff(
        group.id,
        group.id,
        implementer,
        "run-impl",
        Receipt::Delivery(&delivery),
    )
    .await
    .unwrap();
    tasks_store::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(group.id)
    .bind(
        json!({"number": 7, "url": "https://github.com/acme/shop/pull/7", "commit": HEAD})
            .to_string(),
    )
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    group
}

/// The task's pull request as GitHub answers it, with `mergeable` computed against `base`.
fn live(mergeable: Option<bool>, base: &str) -> LivePullRequest {
    LivePullRequest {
        number: 7,
        head: commit(HEAD),
        head_branch: NAME.into(),
        base: commit(base),
        base_branch: "main".into(),
        base_tip: commit(BASE),
        open: true,
        draft: false,
        mergeable,
        queued: false,
    }
}

/// GitHub answers `answers` in order, then `rest` on every later read.
async fn github(answers: Vec<LivePullRequest>, rest: LivePullRequest) -> Arc<MergeQueue> {
    let queue = laravel::container::resolve::<MergeQueue>().await.unwrap();
    *queue.reads.lock().unwrap() = 0;
    *queue.answers.lock().unwrap() = answers.into();
    *queue.live.lock().unwrap() = Some(rest);
    queue.into()
}

fn reads(queue: &MergeQueue) -> usize {
    *queue.reads.lock().unwrap()
}

async fn rounds(task: i64) -> i64 {
    tasks_store::sql("SELECT COUNT(*) FROM task_conflict_rounds WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap_or(0)
}

/// One event, as a webhook or a reconciliation tick sends it after reading a conflict.
async fn event(fake: &Arc<Fake>, task: i64) -> ConflictCheck {
    conflict::event(fake.host(), task, 7, Some(false))
        .await
        .unwrap()
}

#[laravel::test(app = app)]
async fn an_unknown_mergeability_starts_nothing_and_a_later_read_starts_the_round(
    _app: Application,
) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    // GitHub answers `null`, then a clean answer for a base older than the target's tip, then the conflict.
    let queue = github(
        vec![live(None, BASE), live(Some(true), OLD)],
        live(Some(false), BASE),
    )
    .await;

    // Each read answers at once, starts nothing and leaves nothing running in the background.
    assert_eq!(event(&fake, group.id).await, ConflictCheck::None);
    tokio::task::yield_now().await;
    assert_eq!(reads(&queue), 1);
    assert_eq!(event(&fake, group.id).await, ConflictCheck::None);
    assert_eq!(reads(&queue), 2);
    assert_eq!(rounds(group.id).await, 0);

    // The reconciler's next read finds the conflict.
    assert_eq!(event(&fake, group.id).await, ConflictCheck::Started);
    assert_eq!(reads(&queue), 3);
    assert_eq!(rounds(group.id).await, 1);
}

#[laravel::test(app = app)]
async fn an_event_that_github_answers_at_once_starts_the_round(_app: Application) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(Some(false), BASE)).await;

    assert_eq!(event(&fake, group.id).await, ConflictCheck::Started);
    assert_eq!(reads(&queue), 1);
}

#[laravel::test(app = app)]
async fn resolve_conflicts_answers_unknown_mergeability_and_checks_nothing_again(
    _app: Application,
) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(None, BASE)).await;

    let refused = conflict::request(fake.host(), group.id).await.unwrap_err();
    assert_eq!(refused.code, "tasks.mergeability_unknown", "{refused:?}");
    // `request` returns the refusal itself and nothing reads GitHub again.
    tokio::task::yield_now().await;
    assert_eq!(reads(&queue), 1);
    assert_eq!(rounds(group.id).await, 0);
}

#[laravel::test(app = app)]
async fn a_clean_or_unknown_read_costs_no_conflict_read_and_a_running_round_still_answers(
    _app: Application,
) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(Some(false), BASE)).await;

    // The caller's own read shows no conflict: no round can start, so GitHub is not read again.
    for mergeable in [None, Some(true)] {
        let check = conflict::event(fake.host(), group.id, 7, mergeable).await;
        assert_eq!(check.unwrap(), ConflictCheck::None);
    }
    assert_eq!(reads(&queue), 0);

    assert_eq!(event(&fake, group.id).await, ConflictCheck::Started);
    assert_eq!(reads(&queue), 1);
    // The running round answers from its record, whatever the caller read.
    for mergeable in [None, Some(true)] {
        let check = conflict::event(fake.host(), group.id, 7, mergeable).await;
        assert_eq!(check.unwrap(), ConflictCheck::Repairing);
    }
    assert_eq!(reads(&queue), 1);
}

#[laravel::test(app = app)]
async fn conflicted_draft_rechecks_the_publication_and_keeps_feedback_through_resume(
    _app: Application,
) {
    let group = published_for_a_round().await;
    let task = group.id;
    let fake = fake("awake").await;
    let mut reviewer = queue(&group, Role::Reviewer, Some(commit(HEAD)), "Review")
        .await
        .unwrap();
    reviewer.review.draft = Some(Draft {
        head: commit(HEAD),
        needs_evidence: true,
        reviewed: true,
        rejection: None,
        ci: None,
        ready: false,
        update_body: false,
    });
    let source = "issue_comment:5";
    feedback::append(task, source, "Preserve the requested change")
        .await
        .unwrap();
    store::save(task, &reviewer).await.unwrap();
    let mut draft = live(Some(false), BASE);
    draft.draft = true;
    let mut moved = draft.clone();
    moved.head = commit(OLD);
    let queue = github(vec![moved], draft).await;
    // Unrelated pending feedback is an independent hold.
    assert_eq!(event(&fake, task).await, ConflictCheck::None);
    assert_eq!(reads(&queue), 0);
    reviewer.feedback_source = Some(source.into());
    reviewer.feedback_base = Some(commit(OLD));
    store::save(task, &reviewer).await.unwrap();
    assert_eq!(event(&fake, task).await, ConflictCheck::None);
    assert_eq!(rounds(task).await, 0);

    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.timeout", "Lost reply."));
    conflict::request(fake.host(), task).await.unwrap();
    fake.settle(fake.operation_inputs()[0].0).await.unwrap();
    assert_eq!(event(&fake, task).await, ConflictCheck::Repairing);
    turn_failures::assert_causes(task, &[("dispatch_failed", Some("timeout"))]).await;
    let current = store::workflow(task).await.unwrap().unwrap();
    assert_eq!(current.feedback_base, Some(commit(OLD)));
    assert_eq!(current.feedback_source.as_deref(), Some(source));
    assert!(current.review.draft.is_none());
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            prompt: Some(prompt),
            ..
        },
        ..
    }) = current.step
    else {
        panic!("failed dispatch must retain its prompt")
    };
    assert!(prompt.contains("Preserve the requested change") && prompt.contains(BASE));
    feedback::append(task, "review:6", "Next request")
        .await
        .unwrap();
    *fake.turn_refusal.lock().unwrap() = None;
    dispatch_feedback(&*fake.host(), task).await.unwrap();
    assert_eq!(fake.calls(), ["prepare_task_merge", "task_turn"]);
    conflict::request(fake.host(), task).await.unwrap();
    assert_eq!(
        fake.calls(),
        ["prepare_task_merge", "task_turn", "task_turn"]
    );
    let requests = fake.request_ids.lock().unwrap().clone();
    assert_eq!(requests[0], requests[1]);
    assert_eq!(rounds(task).await, 1);
    assert_eq!(feedback::next(task).await.unwrap().unwrap().source, source);
}

/// A conflict round whose base cannot be fetched flags its cause, with no retry of its own and no turn sent.
#[laravel::test(app = app)]
async fn turn_failure_causes_name_a_failed_conflict_fetch(_app: Application) {
    let task = published_for_a_round().await.id;
    let fake = fake("awake").await;
    let _queue = github(vec![], live(Some(false), BASE)).await;
    *fake.merge_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prepare_failed",
        "fatal: https://user:synthetic-test-value@example.test",
    ));
    conflict::request(fake.host(), task).await.unwrap();
    fake.settle(fake.operation_inputs()[0].0).await.unwrap();
    let flag = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::TurnFailed);
    turn_failures::assert_causes(task, &[("dispatch_failed", Some("prepare_failed"))]).await;
    assert!(
        crate::retries::get(task, crate::retries::RetryKind::TurnDispatch)
            .await
            .unwrap()
            .is_none()
    );
    assert!(fake.prompts.lock().unwrap().is_empty());
}

/// The reviews of `task` are from before a review recorded which objectives it assessed.
pub(super) async fn assessed_before_digests(task: i64) {
    tasks_store::sql("UPDATE task_handoffs SET objectives_sha256 = NULL WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn conflicted_draft_wake_rechecks_a_retried_publication_without_an_event(_app: Application) {
    use crate::workflow::{review_guard_tests as reviews, tests};

    let task = published_for_a_round().await.id;
    let mut group = tasks::find(task).await.unwrap();
    group.objectives.as_mut().unwrap()[0].requires_hosted_ci = true;
    tasks_store::save(&group, Utc::now()).await.unwrap();
    assessed_before_digests(task).await;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(Some(false), BASE)).await;
    assert_eq!(event(&fake, task).await, ConflictCheck::Started);
    fake.settle(fake.operation_inputs()[0].0).await.unwrap();

    let head = reviews::sha(2);
    let handoff = fake.request_ids.lock().unwrap()[0].to_string();
    let receipt = ReceiptFile::Present(reviews::delivery_of(&head).to_string());
    let finished = tests::observation("thread-impl", "finished", tests::finished("run-1"));
    assert!(tests::apply(task, &finished).await);
    let (settled, files) = tests::settled("run-1", &[(&handoff, receipt)]);
    let done = tests::observation("thread-impl", "settled", settled);
    assert!(tests::apply_with(task, &done, &files).await);
    assert!(reviews::run_check(task).await.is_none());
    *fake.publish_refusal.lock().unwrap() = Some(Refusal::conflict(
        "tasks.branch_push_failed",
        "Unavailable.",
    ));
    assert!(publish::release(&fake.host(), task).await.is_err());
    *fake.publish_refusal.lock().unwrap() = None;
    *fake.power.lock().unwrap() = "asleep";

    // Resolve conflicts sees A. The wake publishes B, which already
    // conflicts with a new base tip. No webhook or poll follows the retry.
    let mut next = live(Some(false), BASE);
    next.head = head.clone();
    next.base_tip = reviews::sha(3);
    next.draft = true;
    queue
        .answers
        .lock()
        .unwrap()
        .push_back(live(Some(false), BASE));
    *queue.live.lock().unwrap() = Some(next.clone());
    conflict::request(fake.host(), task).await.unwrap();
    woken(&fake).await;

    assert_eq!(*queue.published.lock().unwrap(), [task]);
    assert_eq!(
        *fake.push_heads.lock().unwrap(),
        [Some(commit(HEAD)), Some(commit(HEAD))]
    );
    assert!(publish::already_published(task, &head).await.unwrap());
    // The review of B went out at once, though its objective needs hosted CI. The refresh leaves the running turn alone.
    assert_eq!(rounds(task).await, 1);
    {
        let prompts = fake.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].contains(&format!("review checked commit {}", head.as_str())));
    }
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let waiting = workflow.review.draft.unwrap();
    assert!(waiting.needs_evidence && !waiting.reviewed);
    let Step::Agent(ActiveAgent {
        turn: Turn::Accepted { run_id, .. },
        handoffs,
        ..
    }) = workflow.step
    else {
        panic!("the reviewer was sent")
    };
    // Its verdict frees the conflict, still without any CI on B.
    let sent = fake.request_ids.lock().unwrap()[1];
    let thread = format!("{}{sent}", orbit_proto::rpc::REVIEW_THREAD);
    let receipt = ReceiptFile::Present(reviews::approval_of(&head).to_string());
    let finished = tests::observation(&thread, "review-finished", tests::finished(&run_id));
    assert!(tests::apply(task, &finished).await);
    let (settled, files) = tests::settled(&run_id, &[(handoffs.last().unwrap(), receipt)]);
    let done = tests::observation(&thread, "review-settled", settled);
    assert!(tests::apply_with(task, &done, &files).await);
    assert_eq!(event(&fake, task).await, ConflictCheck::Started);
    assert_eq!(rounds(task).await, 2);
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let round = workflow.merge_round.unwrap();
    assert_eq!((round.head, round.base), (head, next.base_tip));
}

enum StoredRound {
    Legacy,
    Current,
}

/// The push landed but publication failed. Retry the pull request step while the task sleeps.
async fn recovered_text(assumptions: &[&str], stored: StoredRound) -> String {
    use crate::workflow::{review_guard_tests as reviews, tests};

    let task = published_for_a_round().await.id;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(Some(false), BASE)).await;
    assert_eq!(event(&fake, task).await, ConflictCheck::Started);
    fake.settle(fake.operation_inputs()[0].0).await.unwrap();
    if matches!(stored, StoredRound::Legacy) {
        // A round stored before publication tracked body preservation still updates the description.
        let mut state = json!(store::workflow(task).await.unwrap().unwrap());
        assert_eq!(
            state.as_object_mut().unwrap().remove("preserve_pr_body"),
            Some(json!(true))
        );
        store::save(task, &serde_json::from_value(state).unwrap())
            .await
            .unwrap();
    }
    let old = "Reversible assumptions of this delivery:\n\n    Sorted by name.";
    *fake.pull_text.lock().unwrap() = old.into();

    let head = reviews::sha(2);
    let handoff = fake.request_ids.lock().unwrap()[0].to_string();
    let mut delivery = reviews::delivery_of(&head);
    delivery["assumptions"] = json!(assumptions);
    let finished = tests::observation("thread-impl", "finished", tests::finished("run-1"));
    assert!(tests::apply(task, &finished).await);
    let receipt = ReceiptFile::Present(delivery.to_string());
    let (settled, files) = tests::settled("run-1", &[(&handoff, receipt)]);
    let done = tests::observation("thread-impl", "settled", settled);
    assert!(tests::apply_with(task, &done, &files).await);
    assert!(reviews::run_check(task).await.is_none());
    *fake.publish_refusal.lock().unwrap() =
        Some(Refusal::conflict("tasks.github_failed", "Unavailable."));
    assert!(publish::release(&fake.host(), task).await.is_err());
    let mut pushed = live(None, BASE);
    pushed.head = head.clone();
    pushed.draft = true;
    *queue.live.lock().unwrap() = Some(pushed);
    *fake.power.lock().unwrap() = "asleep";

    // While GitHub still refuses publication, nothing counts as published and no review starts.
    conflict::request(fake.host(), task).await.unwrap();
    let retry = fake.operation_inputs().last().unwrap().0;
    assert_eq!(
        fake.settle(retry).await.unwrap().error_code.as_deref(),
        Some("tasks.github_failed")
    );
    assert_eq!(
        attention(&tasks::find(task).await.unwrap()),
        Some(AttentionReason::PublishFailed)
    );
    assert!(!publish::already_published(task, &head).await.unwrap());
    assert_eq!(*fake.pull_text.lock().unwrap(), old);
    assert_eq!(fake.prompts.lock().unwrap().len(), 1);

    *fake.publish_refusal.lock().unwrap() = None;
    conflict::request(fake.host(), task).await.unwrap();
    woken(&fake).await;
    assert!(publish::already_published(task, &head).await.unwrap());
    assert!(attention(&tasks::find(task).await.unwrap()).is_none());
    let calls = fake.calls();
    let count = |name: &str| calls.iter().filter(|call| **call == name).count();
    assert_eq!(
        (
            count("export_task_branch"),
            count("push_task_branch"),
            count("instance_check")
        ),
        (1, 1, 0),
        "{calls:?}"
    );
    assert_eq!(fake.prompts.lock().unwrap().len(), 2, "one review");
    fake.pull_text.lock().unwrap().clone()
}

#[laravel::test(app = app)]
async fn a_recovered_conflict_push_preserves_the_approved_description(_app: Application) {
    let text = Box::pin(recovered_text(
        &["Kept the order of main."],
        StoredRound::Current,
    ))
    .await;
    assert_eq!(
        text,
        "Reversible assumptions of this delivery:\n\n    Sorted by name."
    );
}

#[laravel::test(app = app)]
async fn a_recovered_legacy_push_replaces_the_assumptions_on_the_pull_request(_app: Application) {
    let text = Box::pin(recovered_text(
        &["Kept the order of main."],
        StoredRound::Legacy,
    ))
    .await;
    assert!(text.contains(sha_text().as_str()), "{text}");
    assert!(
        text.ends_with("Reversible assumptions of this delivery:\n\n    Kept the order of main."),
        "{text}"
    );
    assert!(!text.contains("Sorted by name."), "{text}");
}

#[laravel::test(app = app)]
async fn a_recovered_legacy_push_without_assumptions_removes_the_section(_app: Application) {
    let text = Box::pin(recovered_text(&[], StoredRound::Legacy)).await;
    assert!(text.contains(sha_text().as_str()), "{text}");
    assert!(!text.contains("assumptions"), "{text}");
}

/// The recovered commit, as the pull request text names it.
fn sha_text() -> Commit {
    crate::workflow::review_guard_tests::sha(2)
}

/// The `problem` the task shows, as its explanation.
async fn problem(task: i64) -> Option<String> {
    let shown = tasks::show(task).await.unwrap();
    shown["problem"]["explanation"].as_str().map(str::to_owned)
}

/// Each refusal of a round that no later read ends by itself is the task's problem at once, on a ready pull request and on
/// a managed draft; a wait or an unanswered read is none, and the round that starts ends it.
#[laravel::test(app = app)]
async fn a_refused_conflict_round_is_a_problem_until_a_round_starts(_app: Application) {
    let task = published_for_a_round().await.id;
    let fake = fake("awake").await;
    let conflicted = live(Some(false), BASE);
    let queue = github(Vec::new(), conflicted.clone()).await;
    let ready = store::workflow(task).await.unwrap().unwrap();
    let mut managed = store::workflow(task).await.unwrap().unwrap();
    managed.review.draft = Some(Draft {
        head: commit(HEAD),
        needs_evidence: false,
        reviewed: true,
        rejection: None,
        ci: None,
        ready: false,
        update_body: false,
    });
    let run = async |statement: &'static str| {
        tasks_store::sql(statement)
            .unwrap()
            .statement()
            .await
            .unwrap();
    };
    for (workflow, draft) in [(&ready, false), (&managed, true)] {
        store::save(task, workflow).await.unwrap();
        let answer = LivePullRequest {
            draft,
            ..conflicted.clone()
        };
        *queue.live.lock().unwrap() = Some(answer.clone());

        // The task's Instance is gone.
        *fake.instance_override.lock().unwrap() =
            Some(Box::new(|facts| facts.status = "failed".into()));
        assert_eq!(event(&fake, task).await, ConflictCheck::None);
        let gone = problem(task).await.expect("a problem");
        assert!(
            gone.contains("no longer exists") && gone.contains("by hand"),
            "{gone}"
        );
        // GitHub does not know yet: nothing new was decided.
        *fake.instance_override.lock().unwrap() = None;
        *queue.live.lock().unwrap() = Some(LivePullRequest {
            mergeable: None,
            ..answer.clone()
        });
        event(&fake, task).await;
        assert_eq!(problem(task).await, Some(gone));

        // The implementer's conversation cannot be continued.
        *queue.live.lock().unwrap() = Some(answer.clone());
        run("UPDATE task_agents SET conversation_id = NULL WHERE role = 'implementer'").await;
        assert_eq!(event(&fake, task).await, ConflictCheck::None);
        let lost = problem(task).await.expect("a problem");
        assert!(lost.contains("conversation"), "{lost}");
        run("UPDATE task_agents SET conversation_id = 'thread-impl' WHERE role = 'implementer'")
            .await;

        // Someone pushed to the pull request.
        *queue.live.lock().unwrap() = Some(LivePullRequest {
            head: commit(OLD),
            ..answer.clone()
        });
        event(&fake, task).await;
        let moved = problem(task).await.expect("a problem");
        assert!(moved.contains("as Orbit published it"), "{moved}");

        // The conflict went away.
        conflict::event(fake.host(), task, 7, Some(true))
            .await
            .unwrap();
        assert_eq!(problem(task).await, None);
        event(&fake, task).await;
        assert!(problem(task).await.is_some());
        *queue.live.lock().unwrap() = Some(answer);
    }
    // A person turned the ready pull request into a draft: their choice, not a problem.
    store::save(task, &ready).await.unwrap();
    assert_eq!(event(&fake, task).await, ConflictCheck::None);
    assert_eq!(problem(task).await, None);
    assert_eq!(rounds(task).await, 0);

    // Ready again, but the implementer cannot continue, until it can.
    *queue.live.lock().unwrap() = Some(conflicted);
    run("UPDATE task_agents SET conversation_id = NULL WHERE role = 'implementer'").await;
    event(&fake, task).await;
    assert!(problem(task).await.is_some());
    run("UPDATE task_agents SET conversation_id = 'thread-impl' WHERE role = 'implementer'").await;
    assert_eq!(event(&fake, task).await, ConflictCheck::Started);
    assert_eq!(problem(task).await, None);
    // The repair runs.
    fake.settle(fake.operation_inputs()[0].0).await.unwrap();
    assert_eq!(event(&fake, task).await, ConflictCheck::Repairing);
    assert_eq!(problem(task).await, None);
}

/// A round on the same head and base does not start twice, and one whose Instance went before its first turn went out
/// cannot go on: the next reconciliation says so.
#[laravel::test(app = app)]
async fn a_conflict_round_that_cannot_repeat_or_continue_is_a_problem(_app: Application) {
    let task = published_for_a_round().await.id;
    let fake = fake("awake").await;
    let _queue = github(Vec::new(), live(Some(false), BASE)).await;
    let before = store::workflow(task).await.unwrap().unwrap();
    assert_eq!(event(&fake, task).await, ConflictCheck::Started);
    fake.settle(fake.operation_inputs()[0].0).await.unwrap();
    // As if the round was recorded, but its first turn never went out.
    let mut unsent = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &mut unsent.step else {
        panic!("expected the implementer")
    };
    active.turn = Turn::Pending {
        request_id: Uuid::now_v7(),
        prompt: Some("Merge".into()),
        event_id: None,
        buffered: Vec::new(),
        last_failure: None,
    };
    store::save(task, &unsent).await.unwrap();
    assert_eq!(event(&fake, task).await, ConflictCheck::Repairing);
    assert_eq!(problem(task).await, None);
    *fake.instance_override.lock().unwrap() =
        Some(Box::new(|facts| facts.status = "failed".into()));
    assert_eq!(event(&fake, task).await, ConflictCheck::Repairing);
    let gone = problem(task).await.expect("a problem");
    assert!(gone.contains("no longer exists"), "{gone}");
    *fake.instance_override.lock().unwrap() = None;

    store::save(task, &before).await.unwrap();
    store::progress(task, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    assert_eq!(event(&fake, task).await, ConflictCheck::None);
    let again = problem(task).await.expect("a problem");
    assert!(again.contains("already tried"), "{again}");
    assert_eq!(rounds(task).await, 1);
}

/// A conflict preempting a draft that already passed review (directly or via approval carry) while waiting on hosted CI
/// preserves `ConflictScope::PriorApproved` and passes `repair = Some(round.head)` to the reviewer, whereas a rejected
/// draft keeps `ConflictScope::Draft`.
#[laravel::test(app = app)]
async fn conflict_on_approved_draft_awaiting_ci_preserves_prior_approved_scope(_app: Application) {
    use crate::workflow::review_guard_tests as reviews;

    let mut group = task_with_instance().await;
    group.objectives.as_mut().unwrap()[0].requires_hosted_ci = true;
    tasks_store::save(&group, Utc::now()).await.unwrap();
    let task = group.id;
    let fake = fake("awake").await;
    let host = fake.host();

    // First-pass delivery on a draft PR awaiting hosted CI.
    let head = reviews::sha(1);
    let incoming = reviews::sha(0xb1);
    let merged = reviews::sha(2);
    let initial = queue(&group, Role::Implementer, None, "Implement feature.")
        .await
        .unwrap();
    store::save(task, &initial).await.unwrap();
    reviews::deliver(task, "deliver-1", &head).await;
    assert!(reviews::run_check(task).await.is_none());
    tasks_store::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(task)
    .bind(
        json!({"number": 7, "url": "https://github.com/acme/shop/pull/7", "commit": head.as_str()})
            .to_string(),
    )
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    tasks::transaction(crate::workflow::published(task, &head))
        .await
        .unwrap();

    // Reviewer approves `head`, which remains a draft waiting on hosted CI (NOT `Step::Approved`).
    reviews::review(task, "review-1", &reviews::approval_of(&head)).await;
    let waiting = store::workflow(task).await.unwrap().unwrap();
    assert!(matches!(waiting.step, Step::Agent(_)));
    assert!(waiting.review_approval_id.is_none());
    assert!(
        waiting
            .review
            .draft
            .as_ref()
            .is_some_and(|d| d.head == head && d.reviewed && !d.ready && !d.rejected())
    );

    // Conflict preempts the approved-but-CI-pending draft.
    let implementer = store::agent_for(task, Role::Implementer).await.unwrap();
    let round = MergeRound {
        head: head.clone(),
        base: incoming.clone(),
        base_branch: "main".into(),
    };
    tasks::transaction(begin_merge_round(
        task,
        implementer,
        round.clone(),
        Uuid::now_v7(),
        &conflict::instruction(&round),
        crate::conflict::Source::Event,
    ))
    .await
    .unwrap();
    let in_conflict = store::workflow(task).await.unwrap().unwrap();
    assert!(in_conflict.conflict_prior_approved);
    assert!(!in_conflict.preserve_pr_body);
    assert_eq!(
        in_conflict.conflict_scope(),
        context::ConflictScope::PriorApproved
    );
    assert_eq!(in_conflict.reviewed_endpoint(), Some(&head));

    // After the merge commit passes checks, the reviewer receives `repair = Some(head)` and narrow repair guidance.
    // Because the draft was never promoted to Ready, its pending body still updates to the new commit.
    reviews::deliver(task, "deliver-merge", &merged).await;
    assert!(reviews::run_check(task).await.is_none());
    assert!(!publication(task).await.unwrap().unwrap().preserve_body);
    tasks::transaction(crate::workflow::published(task, &merged))
        .await
        .unwrap();
    resume(&host, task).await.unwrap();

    let scopes = fake.review_scopes.lock().unwrap().clone();
    assert_eq!(
        scopes,
        vec![ReviewScopes {
            commit: merged.clone(),
            base: Some(incoming.clone()),
            round: Some(head.clone()),
            repair: Some(head.clone()),
        }]
    );
    let review_prompt = fake.prompts.lock().unwrap().last().unwrap().clone();
    assert!(
        review_prompt.contains("Start with the Repair diff (scope repair,"),
        "{review_prompt}"
    );
    assert!(
        review_prompt.contains("Inspect the Repair diff (scope repair)"),
        "{review_prompt}"
    );
    assert!(
        !review_prompt.contains("- First review:"),
        "{review_prompt}"
    );

    // Carried approval on a draft awaiting hosted CI also preserves `PriorApproved`.
    let carried = reviews::sha(3);
    let review_handoff: i64 = tasks_store::sql(
        "SELECT id FROM task_handoffs WHERE task_id = ?1 AND kind = 'review' ORDER BY id DESC LIMIT 1",
    )
    .unwrap()
    .bind(task)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    let digest = carry::digest(group.objectives.as_deref().unwrap()).unwrap();
    tasks_store::sql(
        "INSERT INTO task_approval_carries
            (task_id, pull_request, review_handoff_id, objectives_sha256, source, approved_head, previous_head,
             candidate_head, target_branch, kind, approved_base, candidate_base, target_head, refusal, created_at,
             published_base, hosted_ci)
         VALUES (?1, 7, ?2, ?3, 'delivery', ?4, ?4, ?5, 'main', 'merge', ?6, ?7, ?7, NULL, ?8, ?6, 'pending')",
    )
    .unwrap()
    .bind(task)
    .bind(review_handoff)
    .bind(digest)
    .bind(head.as_str())
    .bind(carried.as_str())
    .bind(BASE)
    .bind(incoming.as_str())
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();

    let mut carried_wf = queue(&group, Role::Reviewer, Some(carried.clone()), "Review.")
        .await
        .unwrap();
    carried_wf.review.draft = Some(Draft {
        head: carried.clone(),
        needs_evidence: false,
        ci: None,
        reviewed: true,
        rejection: None,
        ready: false,
        update_body: false,
    });
    store::save(task, &carried_wf).await.unwrap();
    let carried_round = MergeRound {
        head: carried.clone(),
        base: reviews::sha(0xb2),
        base_branch: "main".into(),
    };
    tasks::transaction(begin_merge_round(
        task,
        implementer,
        carried_round.clone(),
        Uuid::now_v7(),
        &conflict::instruction(&carried_round),
        crate::conflict::Source::Event,
    ))
    .await
    .unwrap();
    let after_carried = store::workflow(task).await.unwrap().unwrap();
    assert!(after_carried.conflict_prior_approved);
    assert!(!after_carried.preserve_pr_body);
    assert_eq!(
        after_carried.conflict_scope(),
        context::ConflictScope::PriorApproved
    );
    assert_eq!(after_carried.reviewed_endpoint(), Some(&carried));

    // A rejected draft awaiting conflict refresh never inherits `PriorApproved`.
    let rejected_head = reviews::sha(4);
    let reviewer = store::agent_for(task, Role::Reviewer).await.unwrap();
    let rejection: Review =
        serde_json::from_value(reviews::changes_on(&rejected_head, "Broken.")).unwrap();
    let rejection_id = store::handoff(
        task,
        task,
        reviewer,
        "review-reject",
        Receipt::Review(&rejection),
    )
    .await
    .unwrap();
    let mut rejected_wf = queue(
        &group,
        Role::Reviewer,
        Some(rejected_head.clone()),
        "Review.",
    )
    .await
    .unwrap();
    rejected_wf.review.draft = Some(Draft {
        head: rejected_head.clone(),
        needs_evidence: true,
        ci: None,
        reviewed: true,
        rejection: Some(rejection_id),
        ready: false,
        update_body: false,
    });
    store::save(task, &rejected_wf).await.unwrap();
    let rejected_round = MergeRound {
        head: rejected_head.clone(),
        base: reviews::sha(0xb3),
        base_branch: "main".into(),
    };
    tasks::transaction(begin_merge_round(
        task,
        implementer,
        rejected_round.clone(),
        Uuid::now_v7(),
        &conflict::instruction(&rejected_round),
        crate::conflict::Source::Event,
    ))
    .await
    .unwrap();
    let after_rejected = store::workflow(task).await.unwrap().unwrap();
    assert!(!after_rejected.conflict_prior_approved);
    assert!(!after_rejected.preserve_pr_body);
    assert_eq!(
        after_rejected.conflict_scope(),
        context::ConflictScope::Draft
    );
}

/// Once a conflict round's merge commit has passed checks, subsequent post-merge repair and wake turns omit the stale
/// "GitHub confirmed a merge conflict" instruction while keeping `merge_round` pins intact. Pre-merge check failures and
/// any `CHECK_ANCESTRY_REFUSED` failure still include it.
#[laravel::test(app = app)]
async fn post_merge_repairs_omit_conflict_instruction_while_pre_merge_and_ancestry_refusal_keep_it(
    _app: Application,
) {
    use crate::workflow::review_guard_tests as reviews;

    let group = published_for_a_round().await;
    let task = group.id;
    let implementer = store::agent_for(task, Role::Implementer).await.unwrap();
    let round = MergeRound {
        head: commit(HEAD),
        base: commit(BASE),
        base_branch: "main".into(),
    };
    let check_run = task_checks::Run {
        kind: task_checks::Kind::Command,
        project: true,
        refusal: None,
    };
    let settle_output = |commit: Commit, exit_code: i64, output: &'static str| async move {
        let pending = pending_check(task).await.unwrap().expect("pending check");
        assert_eq!(pending.commit, commit);
        let checked = Ok(Checked {
            objective_results: vec![],
            project_exit_code: Some(exit_code),
            deliverables: Vec::new(),
            exit_code,
            output: output.into(),
            report: None,
        });
        Box::pin(tasks::transaction(async {
            Box::pin(settle_and_record(
                task,
                pending.handoff_id,
                pending.commit,
                check_run,
                checked,
            ))
            .await
        }))
        .await
        .unwrap()
        .0
    };

    tasks::transaction(begin_merge_round(
        task,
        implementer,
        round.clone(),
        Uuid::now_v7(),
        &conflict::instruction(&round),
        crate::conflict::Source::Event,
    ))
    .await
    .unwrap();
    let initial_wf = store::workflow(task).await.unwrap().unwrap();
    assert!(!initial_wf.conflict_merged);
    assert!(initial_wf.preserve_pr_body);
    assert!(
        reviews::implementer_prompt(task)
            .await
            .contains("GitHub confirmed a merge conflict")
    );

    // Pre-merge failed check keeps the conflict instruction.
    let pre_fail = reviews::sha(2);
    reviews::deliver(task, "pre-fail", &pre_fail).await;
    assert!(settle_output(pre_fail, 1, "compile error").await.is_some());
    let wf = store::workflow(task).await.unwrap().unwrap();
    assert!(!wf.conflict_merged);
    let pre_fail_prompt = reviews::implementer_prompt(task).await;
    assert!(
        pre_fail_prompt.contains("GitHub confirmed a merge conflict")
            && pre_fail_prompt.contains(BASE),
        "{pre_fail_prompt}"
    );

    // Pre-merge ancestry refusal keeps the conflict instruction.
    let pre_ancestry = reviews::sha(3);
    reviews::deliver(task, "pre-ancestry", &pre_ancestry).await;
    assert!(
        settle_output(pre_ancestry, 1, CHECK_ANCESTRY_REFUSED)
            .await
            .is_some()
    );
    let wf = store::workflow(task).await.unwrap().unwrap();
    assert!(!wf.conflict_merged);
    assert!(
        reviews::implementer_prompt(task)
            .await
            .contains("GitHub confirmed a merge conflict")
    );

    let assert_round_pinned = |wf: &Workflow| {
        let actual = wf.merge_round.as_ref().expect("merge_round stays pinned");
        assert_eq!(
            (&actual.head, &actual.base, actual.base_branch.as_str()),
            (&round.head, &round.base, round.base_branch.as_str())
        );
    };

    // Once the merge commit passes checks, `conflict_merged` flips true while `merge_round` stays pinned.
    let merged = reviews::sha(4);
    reviews::deliver(task, "merged", &merged).await;
    assert!(settle_output(merged.clone(), 0, "ok").await.is_none());
    let wf = store::workflow(task).await.unwrap().unwrap();
    assert_round_pinned(&wf);
    assert!(wf.conflict_merged);

    // Reviewer requests changes on the merge commit -> post-merge repair omits stale conflict instruction.
    let verdict = reviews::blocked(
        &merged,
        &[],
        &[reviews::blocker("F1", "Keep incoming error path")],
    );
    reviews::review(task, "review-merge", &verdict).await;
    let wf = store::workflow(task).await.unwrap().unwrap();
    assert_round_pinned(&wf);
    assert!(wf.conflict_merged);
    assert!(!wf.conflict_prior_approved);
    assert!(wf.preserve_pr_body);
    let repair_prompt = reviews::implementer_prompt(task).await;
    assert!(
        !repair_prompt.contains("GitHub confirmed a merge conflict"),
        "{repair_prompt}"
    );
    assert!(repair_prompt.contains("Keep incoming error path"));

    // Post-merge non-ancestry check failure also omits the conflict instruction.
    let post_fail = reviews::sha(5);
    reviews::deliver(task, "post-fail", &post_fail).await;
    assert!(settle_output(post_fail, 1, "test failed").await.is_some());
    let wf = store::workflow(task).await.unwrap().unwrap();
    assert_round_pinned(&wf);
    assert!(wf.conflict_merged);
    let post_fail_prompt = reviews::implementer_prompt(task).await;
    assert!(
        !post_fail_prompt.contains("GitHub confirmed a merge conflict"),
        "{post_fail_prompt}"
    );

    // Post-merge `task:start` wake after an accepted turn fails also omits the conflict instruction.
    super::tests::accept(task, "post-fail-run", Role::Implementer, "").await;
    let mut running = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Accepted { terminal, .. },
        ..
    }) = &mut running.step
    else {
        panic!("expected accepted post-merge repair turn");
    };
    *terminal = true;
    store::save(task, &running).await.unwrap();
    tasks_store::flag(
        task,
        AttentionReason::TurnFailed,
        Some("Turn failed."),
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(reviews::start(task).await);
    let wake_prompt = reviews::implementer_prompt(task).await;
    assert!(
        wake_prompt.contains("Retry the previous failed turn"),
        "{wake_prompt}"
    );
    assert!(
        !wake_prompt.contains("GitHub confirmed a merge conflict"),
        "{wake_prompt}"
    );

    // Post-merge ancestry refusal (history rewrite dropping the merge) re-injects the conflict instruction.
    let rewritten = reviews::sha(6);
    reviews::deliver(task, "rewritten", &rewritten).await;
    assert!(
        settle_output(rewritten, 1, CHECK_ANCESTRY_REFUSED)
            .await
            .is_some()
    );
    let wf = store::workflow(task).await.unwrap().unwrap();
    assert!(!wf.conflict_merged);
    let ancestry_prompt = reviews::implementer_prompt(task).await;
    assert!(
        ancestry_prompt.contains("GitHub confirmed a merge conflict")
            && ancestry_prompt.contains(BASE),
        "{ancestry_prompt}"
    );

    // Completing the conflict round clears `merge_round`, `conflict_prior_approved`, and `conflict_merged`.
    let final_merge = reviews::sha(7);
    reviews::deliver(task, "final-merge", &final_merge).await;
    assert!(settle_output(final_merge.clone(), 0, "ok").await.is_none());
    let approved = reviews::approve_resolved(&final_merge, &["F1"]);
    reviews::review(task, "review-final-merge", &approved).await;
    assert!(publication(task).await.unwrap().unwrap().preserve_body);
    tasks::transaction(crate::workflow::published(task, &final_merge))
        .await
        .unwrap();
    let finished = store::workflow(task).await.unwrap().unwrap();
    assert!(finished.merge_round.is_none());
    assert!(!finished.conflict_prior_approved);
    assert!(!finished.conflict_merged);
    assert!(!finished.preserve_pr_body);
}

/// Starts a `PriorApproved` conflict round on `HEAD` against `BASE` and renames the fixture's initial approval
/// handoff away from `"run-1"` so `Fake`'s sequential `"run-1"`, `"run-2"`, ... dispatches do not collide with it.
async fn start_prior_approved_conflict_round(
    mode: crate::model::TaskMode,
) -> (i64, Arc<Fake>, Arc<dyn Host>) {
    let group = published_for_a_round().await;
    let task = group.id;
    tasks_store::sql(
        "UPDATE task_handoffs SET run_id = 'run-approved' WHERE task_id = ?1 AND run_id = 'run-1'",
    )
    .unwrap()
    .bind(task)
    .statement()
    .await
    .unwrap();
    let fake = fake("awake").await;
    let host = fake.host();
    let implementer = store::agent_for(task, Role::Implementer).await.unwrap();

    if mode == crate::model::TaskMode::Manual {
        tasks_store::sql("UPDATE tasks SET mode = 'interactive' WHERE id = ?1")
            .unwrap()
            .bind(task)
            .statement()
            .await
            .unwrap();
        let mut workflow = store::workflow(task).await.unwrap().unwrap();
        workflow.interactive = Some(InteractiveWorkflow {
            turns: 1,
            finished_commit: Some(commit(HEAD)),
            ..InteractiveWorkflow::default()
        });
        store::save(task, &workflow).await.unwrap();
    }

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
        &conflict::instruction(&round),
        crate::conflict::Source::Event,
    ))
    .await
    .unwrap();
    assert!(
        store::workflow(task)
            .await
            .unwrap()
            .unwrap()
            .conflict_prior_approved
    );
    (task, fake, host)
}

/// Trusted feedback queued during an interactive `PriorApproved` conflict round starts a fresh feedback review loop
/// without inheriting conflict-only review scope, while preserving `conflict_merged` so stale merge instructions do
/// not reappear on later repairs.
#[laravel::test(app = app)]
async fn interactive_feedback_fixup_during_prior_approved_conflict_round_clears_conflict_only_scope(
    _app: Application,
) {
    use crate::workflow::review_guard_tests as reviews;

    let (task, fake, host) =
        start_prior_approved_conflict_round(crate::model::TaskMode::Manual).await;

    // The merge commit passes checks, flipping `conflict_merged = true`.
    let merged = reviews::sha(2);
    reviews::deliver(task, "deliver-merge", &merged).await;
    assert!(reviews::run_check(task).await.is_none());
    assert!(
        store::workflow(task)
            .await
            .unwrap()
            .unwrap()
            .conflict_merged
    );

    // Trusted feedback is pending when the merge review approves, triggering `queue_fixup`.
    let source = FeedbackSource::Review(5).key();
    feedback::append(task, &source, "Handle an empty cart.")
        .await
        .unwrap();
    reviews::review(task, "rev-merge", &reviews::approval_of(&merged)).await;

    let after_fixup = store::workflow(task).await.unwrap().unwrap();
    assert!(after_fixup.merge_round.is_some());
    assert!(!after_fixup.conflict_prior_approved);
    assert!(!after_fixup.preserve_pr_body);
    assert!(after_fixup.conflict_merged);
    assert_eq!(after_fixup.conflict_scope(), context::ConflictScope::Draft);
    assert_eq!(after_fixup.reviewed_endpoint(), None);

    // The feedback delivery gets a full feedback review (not conflict-only `scope repair`).
    let fixup = reviews::sha(3);
    reviews::deliver(task, "deliver-fixup", &fixup).await;
    assert!(reviews::run_check(task).await.is_none());
    resume(&host, task).await.unwrap();

    let scopes = fake.review_scopes.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        scopes,
        ReviewScopes {
            commit: fixup.clone(),
            base: Some(commit(BASE)),
            round: Some(merged.clone()),
            repair: None,
        }
    );
    let prompt = fake.prompts.lock().unwrap().last().unwrap().clone();
    for expected in [
        "Handle an empty cart.",
        "- First review:",
        "- Conflict review: compare against the Incoming base diff",
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
    for forbidden in [
        "Start with the Repair diff (scope repair,",
        "Inspect the Repair diff (scope repair)",
    ] {
        assert!(!prompt.contains(forbidden), "{forbidden}\n{prompt}");
    }

    // A later rejection of the feedback delivery still omits stale conflict merge instructions.
    reviews::answer(
        task,
        &reviews::blocked(&fixup, &[], &[reviews::blocker("F1", "Guard empty input.")]),
    )
    .await;
    let repair_prompt = reviews::implementer_prompt(task).await;
    assert!(
        repair_prompt.contains("Guard empty input."),
        "{repair_prompt}"
    );
    assert!(
        !repair_prompt.contains("GitHub confirmed a merge conflict"),
        "{repair_prompt}"
    );
}

/// After exhausting reviews in a `PriorApproved` conflict round, a guided restart (`begin_loop()`) clears
/// `conflict_prior_approved`, binds `repair = None`, and opens a whole-change review with unresolved findings rather
/// than requesting an unavailable `repair` scope.
#[laravel::test(app = app)]
async fn guided_restart_after_exhausted_prior_approved_conflict_round_uses_whole_change_review_without_repair_scope(
    _app: Application,
) {
    use crate::workflow::review_guard_tests as reviews;

    let (task, fake, host) =
        start_prior_approved_conflict_round(crate::model::TaskMode::Autopilot).await;

    // Exhaust the 3-review budget while leaving 2 unresolved blockers (`F3`, `F4`).
    let verdicts = [
        (
            reviews::sha(2),
            reviews::blocked(
                &reviews::sha(2),
                &[],
                &[
                    reviews::blocker("F1", "Fix issue 1."),
                    reviews::blocker("F2", "Fix issue 2."),
                    reviews::blocker("F3", "Fix issue 3."),
                    reviews::blocker("F4", "Fix issue 4."),
                ],
            ),
        ),
        (
            reviews::sha(3),
            reviews::blocked(
                &reviews::sha(3),
                &[
                    ("F1", "resolved"),
                    ("F2", "still_blocking"),
                    ("F3", "still_blocking"),
                    ("F4", "still_blocking"),
                ],
                &[],
            ),
        ),
        (
            reviews::sha(4),
            reviews::blocked(
                &reviews::sha(4),
                &[
                    ("F2", "resolved"),
                    ("F3", "still_blocking"),
                    ("F4", "still_blocking"),
                ],
                &[],
            ),
        ),
    ];
    for (idx, (candidate, verdict)) in verdicts.iter().enumerate() {
        let step = idx + 1;
        reviews::deliver(task, &format!("deliver-{step}"), candidate).await;
        assert!(reviews::run_check(task).await.is_none());
        tasks::transaction(crate::workflow::published(task, candidate))
            .await
            .unwrap();
        resume(&host, task).await.unwrap();
        reviews::answer(task, verdict).await;
        let _ = tasks::transaction(return_findings(task, candidate, None))
            .await
            .unwrap();
    }

    let mut held = store::workflow(task).await.unwrap().unwrap();
    assert!(held.review.held && held.review.needs_correction());
    assert!(!held.conflict_prior_approved);
    // Also verify a legacy persisted workflow that still carried `conflict_prior_approved = true` is cleaned up.
    held.conflict_prior_approved = true;
    store::save(task, &held).await.unwrap();

    let row = tasks::find(task).await.unwrap();
    check_guidance(&row, Some("Rewrite the merge helper."))
        .await
        .unwrap();
    assert!(
        tasks::transaction(Box::pin(prepare_start_with(
            task,
            Some("Rewrite the merge helper."),
        )))
        .await
        .unwrap()
    );
    tasks_store::clear(task, Utc::now()).await.unwrap();

    let mut restarted = store::workflow(task).await.unwrap().unwrap();
    assert!(!restarted.conflict_prior_approved);
    assert_eq!(restarted.conflict_scope(), context::ConflictScope::Draft);
    assert_eq!(restarted.reviewed_endpoint(), None);
    // Even if the flag were set manually on a post-`begin_loop()` workflow, scope and endpoint still agree.
    restarted.conflict_prior_approved = true;
    assert_eq!(restarted.conflict_scope(), context::ConflictScope::Draft);
    assert_eq!(restarted.reviewed_endpoint(), None);

    let next_candidate = reviews::sha(5);
    reviews::deliver(task, "deliver-4", &next_candidate).await;
    assert!(reviews::run_check(task).await.is_none());
    tasks::transaction(crate::workflow::published(task, &next_candidate))
        .await
        .unwrap();
    resume(&host, task).await.unwrap();

    let scopes = fake.review_scopes.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        scopes,
        ReviewScopes {
            commit: next_candidate.clone(),
            base: Some(commit(BASE)),
            round: Some(commit(HEAD)),
            repair: None,
        }
    );
    let prompt = fake.prompts.lock().unwrap().last().unwrap().clone();
    for expected in [
        "- First review:",
        "- Unresolved findings (2).",
        "- Conflict review: compare against the Incoming base diff",
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
    for forbidden in [
        "Start with the Repair diff (scope repair,",
        "Inspect the Repair diff (scope repair)",
        "- Repair diff:",
    ] {
        assert!(!prompt.contains(forbidden), "{forbidden}\n{prompt}");
    }
}

/// When an approved merge commit in a `PriorApproved` conflict round fails hosted CI, `join()` clears
/// `conflict_prior_approved` and records the approved merge commit so the subsequent CI repair review binds
/// `repair = Some(merged)` and renders post-approval CI-fix guidance for `merged..ci_fix` (both initially and
/// when rebuilt after publication).
#[laravel::test(app = app)]
async fn post_merge_ci_repair_on_approved_conflict_merge_scopes_review_to_approved_merge_commit(
    _app: Application,
) {
    use crate::workflow::review_guard_tests as reviews;

    let (task, fake, host) =
        start_prior_approved_conflict_round(crate::model::TaskMode::Autopilot).await;

    // Merge commit passes local checks, publishes as draft, and is approved by the reviewer.
    let merged = reviews::sha(2);
    reviews::deliver(task, "deliver-merge", &merged).await;
    assert!(reviews::run_check(task).await.is_none());
    reviews::publish(task, &merged).await;
    resume(&host, task).await.unwrap();
    reviews::answer(task, &reviews::approval_of(&merged)).await;

    // Hosted CI fails on the approved merge commit -> `join()` sends a CI repair turn.
    observe_ci(task, &merged, CiOutcome::Red, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(task, &merged, Some("integration_test failed")))
            .await
            .unwrap()
    );

    let after_join = store::workflow(task).await.unwrap().unwrap();
    assert!(after_join.merge_round.is_some());
    assert!(after_join.conflict_merged);
    assert!(!after_join.conflict_prior_approved);
    assert!(after_join.preserve_pr_body);
    assert_eq!(after_join.conflict_scope(), context::ConflictScope::Draft);
    assert_eq!(after_join.reviewed_endpoint(), Some(&merged));
    let impl_prompt = reviews::implementer_prompt(task).await;
    assert!(
        impl_prompt.contains("integration_test failed"),
        "{impl_prompt}"
    );
    assert!(
        !impl_prompt.contains("GitHub confirmed a merge conflict"),
        "{impl_prompt}"
    );

    // CI repair commit passes checks and publishes -> reviewer gets `repair = Some(merged)` and CI-fix scope,
    // and keeps preserving the already-published pull request body on the draft push.
    let ci_fix = reviews::sha(3);
    reviews::deliver(task, "deliver-ci-fix", &ci_fix).await;
    assert!(reviews::run_check(task).await.is_none());
    assert!(publication(task).await.unwrap().unwrap().preserve_body);
    let (reviewer, _, initial_prompt) = reviews::reviewer_turn(task).await;
    reviews::publish(task, &ci_fix).await;
    resume(&host, task).await.unwrap();

    let scopes = fake.review_scopes.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        scopes,
        ReviewScopes {
            commit: ci_fix.clone(),
            base: Some(commit(BASE)),
            round: Some(commit(HEAD)),
            repair: Some(merged.clone()),
        }
    );

    let expected_instruction = format!(
        "This commit fixes hosted CI on the already-approved head {}. Review only the repair ({}..{})",
        merged.as_str(),
        merged.as_str(),
        ci_fix.as_str(),
    );
    let expected_repair_diff = format!("- Repair diff: {}..{}\n", merged.as_str(), ci_fix.as_str());
    let forbidden_round_range = format!("{}..{}", HEAD, ci_fix.as_str());

    let assert_ci_fix_prompt = |prompt: &str| {
        for expected in [
            expected_instruction.as_str(),
            "integration_test failed",
            "- Post-approval CI fix:",
            expected_repair_diff.as_str(),
        ] {
            assert!(prompt.contains(expected), "{expected}\n{prompt}");
        }
        for forbidden in [
            "- First review:",
            "- Conflict review:",
            "This commit resolves a merge conflict",
            forbidden_round_range.as_str(),
        ] {
            assert!(!prompt.contains(forbidden), "{forbidden}\n{prompt}");
        }
    };
    assert_ci_fix_prompt(&initial_prompt);

    // Rebuilding the reviewer turn after publication preserves the exact same post-approval CI-fix scope.
    store::accept(
        reviewer,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "old".into(),
            run_id: "unrestricted-ci-fix".into(),
        },
    )
    .await
    .unwrap();
    assert!(reviews::start(task).await);
    let (_, _, rebuilt_prompt) = reviews::reviewer_turn(task).await;
    assert_ci_fix_prompt(&rebuilt_prompt);
    resume(&host, task).await.unwrap();
    let rebuilt_scopes = fake.review_scopes.lock().unwrap().last().unwrap().clone();
    assert_eq!(rebuilt_scopes, scopes);
}

/// A pull request that already reached Ready preserves its description across conflict and CI maintenance,
/// including `join` (exhausted-budget branch) and `assign_ci`.
#[laravel::test(app = app)]
async fn ready_pr_maintenance_preserves_body_across_exhausted_join_and_assign_ci(
    _app: Application,
) {
    use crate::workflow::review_guard_tests as reviews;

    let (task, _fake, host) =
        start_prior_approved_conflict_round(crate::model::TaskMode::Autopilot).await;
    let ready_conflict = store::workflow(task).await.unwrap().unwrap();
    assert!(ready_conflict.preserve_pr_body);

    let merged = reviews::sha(2);
    reviews::deliver(task, "deliver-ready-merge", &merged).await;
    assert!(reviews::run_check(task).await.is_none());
    assert!(publication(task).await.unwrap().unwrap().preserve_body);
    reviews::publish(task, &merged).await;
    resume(&host, task).await.unwrap();
    reviews::answer(task, &reviews::approval_of(&merged)).await;

    // Exhaust the automated CI repair budget so `join` takes the held branch.
    for prior in [reviews::sha(0xe1), reviews::sha(0xe2)] {
        let source = FeedbackSource::Checks(prior).key();
        feedback::append(task, &source, "prior failure")
            .await
            .unwrap();
        feedback::complete(task, &source).await.unwrap();
        feedback::charge(task, &source, feedback::CiCharge::Draft)
            .await
            .unwrap();
    }
    observe_ci(task, &merged, CiOutcome::Red, None)
        .await
        .unwrap();
    assert!(
        !tasks::transaction(join(task, &merged, Some("exhausted ci failure")))
            .await
            .unwrap()
    );
    let after_exhausted = store::workflow(task).await.unwrap().unwrap();
    assert!(after_exhausted.review.held);
    assert!(after_exhausted.preserve_pr_body);

    // `assign_ci` on a draft inside a Ready-PR maintenance round also preserves `preserve_pr_body`.
    let assigned = reviews::sha(3);
    assert!(reviews::start(task).await);
    reviews::deliver(task, "deliver-assigned", &assigned).await;
    assert!(reviews::run_check(task).await.is_none());
    reviews::publish(task, &assigned).await;
    resume(&host, task).await.unwrap();
    reviews::answer(task, &reviews::approval_of(&assigned)).await;
    let group = tasks::find(task).await.unwrap();
    let mut wf = store::workflow(task).await.unwrap().unwrap();
    assert!(wf.preserve_pr_body);
    assign_ci(&group, &mut wf, assigned, None).await.unwrap();
    assert!(wf.preserve_pr_body);
}

/// An unpromoted autopilot draft (never Ready) keeps `preserve_pr_body = false` across `join` and `assign_ci`
/// so its pending draft text updates to each new commit.
#[laravel::test(app = app)]
async fn unpromoted_draft_ci_repairs_keep_updating_pending_body(_app: Application) {
    use crate::workflow::review_guard_tests as reviews;

    let draft_group = task_with_instance().await;
    let draft_task = draft_group.id;
    let fake = fake("awake").await;
    let host = fake.host();
    let initial = queue(&draft_group, Role::Implementer, None, "Implement.")
        .await
        .unwrap();
    store::save(draft_task, &initial).await.unwrap();
    let first = reviews::sha(11);
    reviews::deliver(draft_task, "deliver-draft-1", &first).await;
    assert!(reviews::run_check(draft_task).await.is_none());
    reviews::publish(draft_task, &first).await;
    resume(&host, draft_task).await.unwrap();
    reviews::answer(draft_task, &reviews::approval_of(&first)).await;
    observe_ci(draft_task, &first, CiOutcome::Red, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(draft_task, &first, Some("draft ci red")))
            .await
            .unwrap()
    );
    assert!(
        !store::workflow(draft_task)
            .await
            .unwrap()
            .unwrap()
            .preserve_pr_body
    );

    let second = reviews::sha(12);
    reviews::deliver(draft_task, "deliver-draft-2", &second).await;
    assert!(reviews::run_check(draft_task).await.is_none());
    assert!(
        !publication(draft_task)
            .await
            .unwrap()
            .unwrap()
            .preserve_body
    );
    reviews::publish(draft_task, &second).await;
    resume(&host, draft_task).await.unwrap();
    reviews::answer(draft_task, &reviews::approval_of(&second)).await;
    let draft_group = tasks::find(draft_task).await.unwrap();
    let mut draft_wf = store::workflow(draft_task).await.unwrap().unwrap();
    assert!(!draft_wf.preserve_pr_body);
    assign_ci(&draft_group, &mut draft_wf, second, None)
        .await
        .unwrap();
    assert!(!draft_wf.preserve_pr_body);
}
