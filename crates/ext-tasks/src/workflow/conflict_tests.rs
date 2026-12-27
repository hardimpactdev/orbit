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

#[laravel::test(app = app)]
async fn conflicted_draft_wake_rechecks_a_retried_publication_without_an_event(_app: Application) {
    use crate::workflow::{review_guard_tests as reviews, tests};

    let task = published_for_a_round().await.id;
    let mut group = tasks::find(task).await.unwrap();
    group.objectives.as_mut().unwrap()[0].requires_hosted_ci = true;
    tasks_store::save(&group, Utc::now()).await.unwrap();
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

/// The push of a round's checked commit landed, but GitHub failed the edit of the pull request's text. Resolve conflicts
/// gives the pull request the text of that delivery before it counts as published and the review starts, also while the
/// task sleeps.
async fn recovered_text(assumptions: &[&str]) -> String {
    use crate::workflow::{review_guard_tests as reviews, tests};

    let task = published_for_a_round().await.id;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(Some(false), BASE)).await;
    assert_eq!(event(&fake, task).await, ConflictCheck::Started);
    fake.settle(fake.operation_inputs()[0].0).await.unwrap();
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

    // While GitHub still fails the edit, nothing counts as published and no review starts.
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
async fn a_recovered_push_replaces_the_assumptions_on_the_pull_request(_app: Application) {
    let text = Box::pin(recovered_text(&["Kept the order of main."])).await;
    assert!(text.contains(sha_text().as_str()), "{text}");
    assert!(
        text.ends_with("Reversible assumptions of this delivery:\n\n    Kept the order of main."),
        "{text}"
    );
    assert!(!text.contains("Sorted by name."), "{text}");
}

#[laravel::test(app = app)]
async fn a_recovered_push_without_assumptions_removes_the_section(_app: Application) {
    let text = Box::pin(recovered_text(&[])).await;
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
